// SPDX-License-Identifier: GPL-3.0-or-later
//! Load on a cloud hub, as its apps and API clients make it (docs/LOAD-TEST-REPORT.md says how the numbers came out).
//!
//!   load seed --database URL --accounts 5000 --devices 2 --tasks 50 --spaces 20 --members 25 --out tokens.json
//!             accounts straight into an EMPTY TEST database, before its hub starts. Never a real one.
//!   load run  --hub 127.0.0.1:8080 --tokens tokens.json --sockets 1000 --ramp 20 --seconds 60 [--every 30]
//!             [--rest 8] [--mcp 2] [--files 0]
//!             sockets that connect over `ramp` seconds; each changes a task every `every` seconds and its account's
//!             other devices hear of it; meanwhile `rest`, `mcp`, `files` clients ask one thing after another
//!   load storm  … --sockets N      all connect at once, are cut off at once, and connect again at once
//!   load shared … --editors N --edits M   the members of one space change the same task and each their own
//!   load slow   … --sockets N      sockets that never read, beside ones that do
//!
//! Prints one JSON object: how many, how many failed and why, and percentiles in milliseconds.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use ondaero_hub::config::Mode;
use ondaero_hub::db::PgSettings;
use ondaero_hub::{store, tasks};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

type Socket = WebSocketStream<TcpStream>;
type Failed = String;

struct Args(HashMap<String, String>);

impl Args {
    fn text(&self, name: &str) -> String {
        self.0
            .get(name)
            .cloned()
            .unwrap_or_else(|| panic!("--{name} is needed"))
    }

    fn number(&self, name: &str, default: usize) -> usize {
        self.0.get(name).map_or(default, |text| {
            text.parse().unwrap_or_else(|_| panic!("--{name}: a number"))
        })
    }
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    let mut given = HashMap::new();
    while let Some(name) = args.next() {
        let name = name.strip_prefix("--").expect("--name value").to_string();
        given.insert(name, args.next().expect("a value"));
    }
    let args = Args(given);
    let result = match command.as_str() {
        "seed" => seed(&args).await,
        "run" => run(&args).await,
        "storm" => storm(&args).await,
        "shared" => shared(&args).await,
        "slow" => slow(&args).await,
        _ => panic!("seed, run, storm, shared or slow"),
    };
    println!("{}", serde_json::to_string_pretty(&result).unwrap());
}

// The accounts

async fn seed(args: &Args) -> Value {
    let settings = PgSettings::new(&args.text("database"));
    let database = store::open_postgres(&settings, Some(&settings), Mode::Cloud)
        .await
        .expect("the database");
    let mut db = database.acquire().await.unwrap();
    let there: i64 = db
        .query_row("SELECT COUNT(*) FROM users", (), |row| row.get(0))
        .await
        .unwrap();
    assert!(
        there <= 1,
        "the database has {there} accounts: only an empty one is seeded"
    );
    db.claim_mode(Mode::Cloud, false).await.unwrap();
    drop(db);
    let (accounts, devices, count) = (
        args.number("accounts", 100),
        args.number("devices", 2),
        args.number("tasks", 50),
    );
    let from = Instant::now();
    let made: Arc<Mutex<BTreeMap<usize, Value>>> = Arc::default();
    let next = Arc::new(AtomicUsize::new(0));
    let mut work = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (database, made, next) = (database.clone(), Arc::clone(&made), Arc::clone(&next));
        work.spawn(async move {
            loop {
                let number = next.fetch_add(1, Relaxed);
                if number >= accounts {
                    return;
                }
                let mut db = database.acquire().await.unwrap();
                let (person, _, _) = tasks::add_user(&mut db, &format!("Load {number}")).await.unwrap();
                tasks::set_profile(&mut db, &person, None, Some(&format!("load{number}@example.test")))
                    .await
                    .unwrap();
                let mut tokens = Vec::new();
                for device in 0..devices {
                    let kind = if device == 0 { "phone" } else { "windows" };
                    let name = format!("{kind} {device}");
                    let added = db.add_device(&name, kind, "owner", "Load", "1", Some(&person)).await;
                    tokens.push(added.unwrap().1);
                }
                let api = tasks::add_token(&mut db, &person, "load", true, None).await.unwrap().1;
                // Straight in: `tasks::create_task` is what the runs measure.
                db.execute(
                    "INSERT INTO tasks (id, title, created_ms, updated_ms, list_id, space_id, created_by, note) \
                     SELECT ?1 || '-' || n, 'Task ' || n, ?3, ?3, l.id, l.space_id, ?1, 'A note of some length, as people write.' \
                     FROM generate_series(1, ?2) n, lists l JOIN space_members m ON m.space_id = l.space_id \
                     WHERE m.user_id = ?1 AND l.is_default = 1",
                    ondaero_hub::params![person, count as i64, store::now_ms()],
                )
                .await
                .unwrap();
                made.lock()
                    .unwrap()
                    .insert(number, json!({"person": person, "tokens": tokens, "api": api}));
            }
        });
    }
    while let Some(done) = work.join_next().await {
        done.unwrap();
    }
    let accounts: Vec<Value> = std::mem::take(&mut *made.lock().unwrap()).into_values().collect();
    // Spaces many people share: the first accounts, `members` to each.
    let mut db = database.acquire().await.unwrap();
    let mut spaces = Vec::new();
    let members = args.number("members", 25);
    for people in accounts.chunks(members).take(args.number("spaces", 0)) {
        let owner = tasks::Actor {
            user_id: people[0]["person"].as_str().unwrap().into(),
            write: true,
            principal: "load".into(),
        };
        let (space, list) = tasks::create_space(&mut db, &owner, "Team").await.unwrap();
        for person in &people[1..] {
            db.execute(
                "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'editor')",
                [space.as_str(), person["person"].as_str().unwrap()],
            )
            .await
            .unwrap();
        }
        spaces.push(json!({"space": space, "list": list.id, "members": people.len()}));
    }
    db.execute_batch("ANALYZE").await.unwrap();
    let rows: i64 = db
        .query_row("SELECT COUNT(*) FROM tasks", (), |row| row.get(0))
        .await
        .unwrap();
    let kept = json!({"accounts": accounts, "spaces": spaces});
    std::fs::write(args.text("out"), serde_json::to_vec(&kept).unwrap()).unwrap();
    json!({"accounts": accounts.len(), "devices": accounts.len() * devices, "tasks": rows,
           "spaces": spaces.len(), "seconds": from.elapsed().as_secs_f64()})
}

// What is measured

#[derive(Default)]
struct Times(Mutex<Vec<f64>>);

impl Times {
    fn add(&self, from: Instant) {
        self.0.lock().unwrap().push(from.elapsed().as_secs_f64() * 1000.0);
    }

    fn wire(&self) -> Value {
        let mut all = self.0.lock().unwrap().clone();
        if all.is_empty() {
            return json!({"count": 0});
        }
        all.sort_by(f64::total_cmp);
        let at = |share: f64| (all[((all.len() - 1) as f64 * share).round() as usize] * 100.0).round() / 100.0;
        json!({"count": all.len(), "p50": at(0.5), "p95": at(0.95), "p99": at(0.99), "max": at(1.0)})
    }
}

#[derive(Default)]
struct Failures(Mutex<BTreeMap<String, usize>>);

impl Failures {
    fn add(&self, what: impl Into<String>) {
        *self.0.lock().unwrap().entry(what.into()).or_default() += 1;
    }

    fn wire(&self) -> Value {
        json!(*self.0.lock().unwrap())
    }
}

// The clients

/// One address of this computer has too few ports for tens of thousands of sockets: they come from several.
async fn connect(hub: &str) -> std::io::Result<TcpStream> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let to: std::net::SocketAddr = hub.parse().expect("--hub: an address and port");
    let socket = tokio::net::TcpSocket::new_v4()?;
    if to.ip().is_loopback() {
        let last = (NEXT.fetch_add(1, Relaxed) % 8 + 1) as u8;
        socket.bind((std::net::Ipv4Addr::new(127, 0, 0, last), 0).into())?;
    }
    let stream = socket.connect(to).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Connects and reads the welcome; how big it was.
async fn open(hub: &str, token: &str) -> Result<(Socket, usize), Failed> {
    let opened = async {
        let stream = connect(hub)
            .await
            .map_err(|error| format!("connect: {:?}", error.kind()))?;
        let small = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .read_buffer_size(4096)
            .write_buffer_size(4096);
        let mut request = format!("ws://{hub}/v1/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::client_async_with_config(request, stream, Some(small))
            .await
            .map_err(|error| match error {
                tokio_tungstenite::tungstenite::Error::Http(answer) => format!("socket: {}", answer.status()),
                _ => "socket: broken".to_string(),
            })?;
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) if text.contains("\"welcome\"") => return Ok((socket, text.len())),
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err("socket: closed".into()),
                Some(Ok(_)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), opened)
        .await
        .unwrap_or_else(|_| Err("welcome: 60 s".into()))
}

/// A client that keeps its connection, as a server's or an app's does.
struct Http {
    hub: String,
    sender: Option<hyper::client::conn::http1::SendRequest<Full<Bytes>>>,
}

impl Http {
    fn new(hub: &str) -> Http {
        Http {
            hub: hub.into(),
            sender: None,
        }
    }

    async fn ask(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Bytes,
    ) -> Result<(u16, Bytes), Failed> {
        if self.sender.as_ref().is_none_or(|sender| sender.is_closed()) {
            let stream = connect(&self.hub)
                .await
                .map_err(|error| format!("connect: {:?}", error.kind()))?;
            let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
                .await
                .map_err(|_| "http: handshake")?;
            tokio::spawn(connection);
            self.sender = Some(sender);
        }
        let mut request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("Host", self.hub.as_str());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let sender = self.sender.as_mut().unwrap();
        let answered = async {
            sender.ready().await.map_err(|_| "http: broken")?;
            let answer = sender
                .send_request(request.body(Full::new(body)).unwrap())
                .await
                .map_err(|_| "http: broken")?;
            let status = answer.status().as_u16();
            let body = answer.into_body().collect().await.map_err(|_| "http: cut off")?;
            Ok::<_, &str>((status, body.to_bytes()))
        };
        let answer = tokio::time::timeout(Duration::from_secs(30), answered).await;
        match answer {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(error)) => {
                self.sender = None;
                Err(error.into())
            }
            Err(_) => {
                self.sender = None;
                Err("http: 30 s".into())
            }
        }
    }
}

#[derive(Clone)]
struct Account {
    tokens: Vec<String>,
    api: String,
    person: String,
}

fn accounts(args: &Args) -> (Vec<Account>, Vec<Value>) {
    let kept: Value = serde_json::from_slice(&std::fs::read(args.text("tokens")).unwrap()).unwrap();
    let text = |value: &Value| value.as_str().unwrap().to_string();
    let accounts = kept["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| Account {
            tokens: account["tokens"].as_array().unwrap().iter().map(text).collect(),
            api: text(&account["api"]),
            person: text(&account["person"]),
        })
        .collect();
    (accounts, kept["spaces"].as_array().unwrap().clone())
}

// A usual day

struct Shared {
    hub: String,
    start: Instant,
    until: Instant,
    every: Duration,
    connected: Times,
    delivered: Times,
    api: Times,
    write: Times,
    mcp: Times,
    upload: Times,
    download: Times,
    failures: Failures,
    open: AtomicUsize,
    welcome_bytes: AtomicU64,
    /// What was changed and how many other devices were to hear of it.
    changes: AtomicUsize,
    expected: AtomicUsize,
    reconnects: AtomicUsize,
}

impl Shared {
    fn over(&self) -> bool {
        Instant::now() >= self.until
    }

    /// A change's title says when it was made.
    fn stamp(&self) -> String {
        format!("at {}", self.start.elapsed().as_micros())
    }

    fn heard(&self, text: &str) {
        if let Some(rest) = text
            .split("\"title\":\"at ")
            .nth(1)
            .or_else(|| text.split("\"title\": \"at ").nth(1))
            && let Some(at) = rest.split('"').next().and_then(|at| at.parse::<u64>().ok())
        {
            self.delivered.add(self.start + Duration::from_micros(at));
        }
    }
}

async fn reader(shared: &Shared, mut stream: SplitStream<Socket>) {
    loop {
        match tokio::time::timeout_at((shared.until + Duration::from_secs(5)).into(), stream.next()).await {
            Err(_) => return,
            Ok(Some(Ok(Message::Text(text)))) if text.contains("\"task\"") => shared.heard(&text),
            Ok(Some(Ok(Message::Close(frame)))) => {
                let code = frame.map_or(0, |frame| u16::from(frame.code));
                return shared.failures.add(format!("socket closed: {code}"));
            }
            Ok(Some(Err(_))) | Ok(None) => return shared.failures.add("socket broken"),
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn device(shared: Arc<Shared>, account: Account, index: usize, wait: Duration) {
    tokio::time::sleep(wait).await;
    let mut tries = 0;
    while !shared.over() {
        let from = Instant::now();
        match open(&shared.hub, &account.tokens[index]).await {
            Ok((socket, bytes)) => {
                shared.connected.add(from);
                shared.welcome_bytes.fetch_add(bytes as u64, Relaxed);
                shared.open.fetch_add(1, Relaxed);
                let (mut sink, stream) = socket.split();
                tokio::select! {
                    () = reader(&shared, stream) => {}
                    () = changes(&shared, &account, index, &mut sink) => {}
                }
                shared.open.fetch_sub(1, Relaxed);
            }
            Err(error) => shared.failures.add(error),
        }
        if shared.over() {
            return;
        }
        // As the apps: a little later each time, not all at once.
        tries += 1;
        shared.reconnects.fetch_add(1, Relaxed);
        let spread = u64::from(rand(index as u64 + tries)) % 1000;
        tokio::time::sleep(Duration::from_millis((500 << tries.min(5)) + spread)).await;
    }
}

fn rand(seed: u64) -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let mut x = u64::from(nanos) ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 13;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    (x >> 32) as u32
}

async fn changes(shared: &Shared, account: &Account, index: usize, sink: &mut SplitSink<Socket, Message>) {
    // Not all at the same moment.
    let first = shared
        .every
        .mul_f64(f64::from(rand(index as u64)) / f64::from(u32::MAX));
    tokio::time::sleep(first).await;
    let mut round = 0u64;
    while !shared.over() {
        let message = if round % 4 == 3 {
            json!({"t": "event", "kind": "battery", "data": {"level": 20 + rand(round) % 80, "charging": false}})
        } else {
            let id = format!("{}-{}", account.person, 1 + rand(round) % 40);
            shared.changes.fetch_add(1, Relaxed);
            shared.expected.fetch_add(account.tokens.len() - 1, Relaxed);
            json!({"t": "task", "op": "put",
                   "task": {"id": id, "title": shared.stamp(), "updated_ms": store::now_ms()}})
        };
        if sink.send(Message::text(message.to_string())).await.is_err() {
            return;
        }
        round += 1;
        tokio::time::sleep(shared.every).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
}

async fn rest(shared: Arc<Shared>, accounts: Arc<Vec<Account>>) {
    let mut http = Http::new(&shared.hub);
    let mut round = 0u64;
    while !shared.over() {
        let account = &accounts[rand(round) as usize % accounts.len()];
        let bearer = format!("Bearer {}", account.api);
        let headers = [("Authorization", bearer.as_str()), ("Content-Type", "application/json")];
        let write = round.is_multiple_of(4);
        let (method, path, body) = match round % 4 {
            0 => (
                "POST",
                "/api/v1/tasks",
                json!({"title": format!("Made {}", rand(round))}).to_string(),
            ),
            1 => ("GET", "/api/v1/tasks?limit=50", String::new()),
            2 => ("GET", "/api/v1/lists", String::new()),
            _ => ("GET", "/api/v1/spaces", String::new()),
        };
        let from = Instant::now();
        match http.ask(method, path, &headers, body.into()).await {
            Ok((200 | 201, _)) if write => shared.write.add(from),
            Ok((200, _)) => shared.api.add(from),
            Ok((status, _)) => shared.failures.add(format!("rest: {status}")),
            Err(error) => {
                shared.failures.add(format!("rest {error}"));
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
        round += 1;
    }
}

async fn mcp(shared: Arc<Shared>, accounts: Arc<Vec<Account>>) {
    let mut http = Http::new(&shared.hub);
    let mut round = 0u64;
    while !shared.over() {
        let account = &accounts[rand(round) as usize % accounts.len()];
        let bearer = format!("Bearer {}", account.api);
        let headers = [
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("MCP-Protocol-Version", "2025-06-18"),
        ];
        let body = json!({"jsonrpc": "2.0", "id": round, "method": "tools/call",
                          "params": {"name": "list_tasks", "arguments": {}}});
        let from = Instant::now();
        match http.ask("POST", "/mcp", &headers, body.to_string().into()).await {
            Ok((200, body)) if !body.windows(8).any(|part| part == b"\"error\":") => shared.mcp.add(from),
            Ok((200, _)) => shared.failures.add("mcp: an error"),
            Ok((status, _)) => shared.failures.add(format!("mcp: {status}")),
            Err(error) => shared.failures.add(format!("mcp {error}")),
        }
        round += 1;
    }
}

async fn files(shared: Arc<Shared>, accounts: Arc<Vec<Account>>, number: usize) {
    let mut http = Http::new(&shared.hub);
    let data = Bytes::from(vec![number as u8; 1024 * 1024]);
    let mut round = number;
    while !shared.over() {
        let account = &accounts[round % accounts.len()];
        let bearer = format!("Bearer {}", account.tokens[0]);
        let headers = [("Authorization", bearer.as_str())];
        let from = Instant::now();
        let sent = http
            .ask("POST", "/v1/files?name=load.bin", &headers, data.clone())
            .await;
        let id = match sent {
            Ok((200 | 201, body)) => {
                shared.upload.add(from);
                let body: Value = serde_json::from_slice(&body).unwrap();
                body["id"].as_str().unwrap().to_string()
            }
            Ok((status, _)) => {
                shared.failures.add(format!("upload: {status}"));
                round += 7;
                continue;
            }
            Err(error) => {
                shared.failures.add(format!("upload {error}"));
                continue;
            }
        };
        let from = Instant::now();
        match http
            .ask("GET", &format!("/v1/files/{id}"), &headers, Bytes::new())
            .await
        {
            Ok((200, body)) if body == data => shared.download.add(from),
            Ok((200, _)) => shared.failures.add("download: not the same"),
            Ok((status, _)) => shared.failures.add(format!("download: {status}")),
            Err(error) => shared.failures.add(format!("download {error}")),
        }
        round += 7;
    }
}

async fn run(args: &Args) -> Value {
    let (accounts, _) = accounts(args);
    let accounts = Arc::new(accounts);
    let sockets = args.number("sockets", 1000);
    let ramp = Duration::from_secs(args.number("ramp", 20) as u64);
    let seconds = Duration::from_secs(args.number("seconds", 60) as u64);
    let start = Instant::now();
    let shared = Arc::new(Shared {
        hub: args.text("hub"),
        start,
        until: start + ramp + seconds,
        every: Duration::from_secs(args.number("every", 30) as u64),
        connected: Times::default(),
        delivered: Times::default(),
        api: Times::default(),
        write: Times::default(),
        mcp: Times::default(),
        upload: Times::default(),
        download: Times::default(),
        failures: Failures::default(),
        open: AtomicUsize::new(0),
        welcome_bytes: AtomicU64::new(0),
        changes: AtomicUsize::new(0),
        expected: AtomicUsize::new(0),
        reconnects: AtomicUsize::new(0),
    });
    // All of an account's devices, then the next account's.
    let devices: Vec<(Account, usize)> = accounts
        .iter()
        .flat_map(|account| (0..account.tokens.len()).map(|index| (account.clone(), index)))
        .take(sockets)
        .collect();
    assert_eq!(devices.len(), sockets, "more sockets than seeded devices");
    let mut work = tokio::task::JoinSet::new();
    for (number, (account, index)) in devices.into_iter().enumerate() {
        let wait = ramp.mul_f64(number as f64 / sockets as f64);
        work.spawn(device(Arc::clone(&shared), account, index, wait));
    }
    for _ in 0..args.number("rest", 8) {
        work.spawn(rest(Arc::clone(&shared), Arc::clone(&accounts)));
    }
    for _ in 0..args.number("mcp", 2) {
        work.spawn(mcp(Arc::clone(&shared), Arc::clone(&accounts)));
    }
    for number in 0..args.number("files", 0) {
        work.spawn(files(Arc::clone(&shared), Arc::clone(&accounts), number));
    }
    tokio::time::sleep_until((shared.until - Duration::from_millis(500)).into()).await;
    let open = shared.open.load(Relaxed);
    while work.join_next().await.is_some() {}
    let lasted = (ramp + seconds).as_secs_f64();
    let rate = |times: &Times| times.0.lock().unwrap().len() as f64 / lasted;
    let welcomes = shared.connected.0.lock().unwrap().len().max(1) as u64;
    json!({
        "sockets_asked": sockets,
        "sockets_open_at_the_end": open,
        "reconnects": shared.reconnects.load(Relaxed),
        "welcome_kib": shared.welcome_bytes.load(Relaxed) / welcomes / 1024,
        "connect_ms": shared.connected.wire(),
        "changes": shared.changes.load(Relaxed),
        "deliveries_expected": shared.expected.load(Relaxed),
        "delivery_ms": shared.delivered.wire(),
        "rest_read_ms": shared.api.wire(),
        "rest_write_ms": shared.write.wire(),
        "rest_per_second": rate(&shared.api) + rate(&shared.write),
        "mcp_ms": shared.mcp.wire(),
        "upload_1mib_ms": shared.upload.wire(),
        "download_1mib_ms": shared.download.wire(),
        "failures": shared.failures.wire(),
    })
}

// Everyone at once

async fn all_at_once(hub: &str, tokens: &[String], times: &Arc<Times>, failures: &Arc<Failures>) -> (Vec<Socket>, f64) {
    let from = Instant::now();
    let mut work = tokio::task::JoinSet::new();
    for token in tokens {
        let (hub, token) = (hub.to_string(), token.clone());
        let (times, failures) = (Arc::clone(times), Arc::clone(failures));
        work.spawn(async move {
            // The first try counts; those the listener's queue refuses come again, as apps do.
            let from = Instant::now();
            for attempt in 0..6 {
                match open(&hub, &token).await {
                    Ok((socket, _)) => {
                        times.add(from);
                        return Some(socket);
                    }
                    Err(error) => failures.add(error),
                }
                tokio::time::sleep(Duration::from_millis((250 << attempt) + u64::from(rand(attempt) % 500))).await;
            }
            None
        });
    }
    let mut open = Vec::new();
    while let Some(socket) = work.join_next().await {
        open.extend(socket.unwrap());
    }
    (open, from.elapsed().as_secs_f64())
}

async fn storm(args: &Args) -> Value {
    let (accounts, _) = accounts(args);
    let hub = args.text("hub");
    let tokens: Vec<String> = accounts
        .into_iter()
        .flat_map(|account| account.tokens)
        .take(args.number("sockets", 1000))
        .collect();
    let mut rounds = Vec::new();
    for _ in 0..args.number("rounds", 3) {
        let (times, failures) = (Arc::default(), Arc::default());
        let (open, seconds) = all_at_once(&hub, &tokens, &times, &failures).await;
        rounds.push(json!({"open": open.len(), "of": tokens.len(), "seconds": seconds,
                           "connect_ms": times.wire(), "failed_tries": failures.wire()}));
        // Cut off, not closed.
        drop(open);
    }
    json!({"rounds": rounds})
}

// One space

async fn shared(args: &Args) -> Value {
    let (accounts, spaces) = accounts(args);
    let hub = args.text("hub");
    let list = spaces[0]["list"].as_str().expect("seed with --spaces").to_string();
    let members = spaces[0]["members"].as_u64().unwrap() as usize;
    let editors = args.number("editors", members).min(members);
    let edits = args.number("edits", 20);
    let start = Instant::now();
    let (heard, failures) = (Arc::new(Times::default()), Arc::new(Failures::default()));
    let last: Arc<Mutex<BTreeMap<usize, String>>> = Arc::default();
    let gate = Arc::new(tokio::sync::Barrier::new(editors));
    let mut work = tokio::task::JoinSet::new();
    for (number, account) in accounts.iter().take(editors).cloned().enumerate() {
        let (hub, list) = (hub.clone(), list.clone());
        let (heard, failures, last, gate) = (
            Arc::clone(&heard),
            Arc::clone(&failures),
            Arc::clone(&last),
            Arc::clone(&gate),
        );
        work.spawn(async move {
            let (socket, _) = open(&hub, &account.tokens[0]).await.expect("a socket");
            let (mut sink, mut stream) = socket.split();
            gate.wait().await;
            let writing = async {
                for _ in 0..edits {
                    for id in ["shared-all".to_string(), format!("shared-{number}")] {
                        let title = format!("at {}", start.elapsed().as_micros());
                        let put = json!({"t": "task", "op": "put", "task": {"id": id, "title": title,
                                         "list_id": list, "updated_ms": store::now_ms()}});
                        sink.send(Message::text(put.to_string())).await.unwrap();
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                std::future::pending::<()>().await;
            };
            let reading = async {
                // Until it has been quiet for a while.
                while let Ok(Some(message)) = tokio::time::timeout(Duration::from_secs(8), stream.next()).await {
                    match message {
                        Ok(Message::Text(text)) => {
                            let Ok(message) = serde_json::from_str::<Value>(text.as_str()) else {
                                continue;
                            };
                            if message["t"] != "task" {
                                continue;
                            }
                            let title = message["task"]["title"].as_str().unwrap_or("").to_string();
                            if let Some(at) = title.strip_prefix("at ").and_then(|at| at.parse().ok()) {
                                heard.add(start + Duration::from_micros(at));
                            }
                            if message["task"]["id"] == "shared-all" {
                                last.lock().unwrap().insert(number, title);
                            }
                        }
                        Ok(Message::Close(_)) | Err(_) => return failures.add("socket closed"),
                        Ok(_) => {}
                    }
                }
            };
            tokio::select! { () = writing => {}, () = reading => {} }
        });
    }
    while let Some(done) = work.join_next().await {
        done.unwrap();
    }
    let seen = last.lock().unwrap();
    let mut ends: Vec<&String> = seen.values().collect();
    ends.sort();
    ends.dedup();
    json!({
        "editors": editors, "changes": editors * edits * 2,
        // One if every device was left with the same.
        "last_states_seen": ends.len(), "devices": seen.len(),
        "delivery_ms": heard.wire(), "failures": failures.wire(),
    })
}

// Those that do not read

async fn slow(args: &Args) -> Value {
    let (accounts, _) = accounts(args);
    let hub = args.text("hub");
    let count = args.number("sockets", 50);
    let changes = args.number("changes", 2000);
    let heard = Arc::new(Times::default());
    let mut held = Vec::new();
    let mut work = tokio::task::JoinSet::new();
    let start = Instant::now();
    for account in accounts.iter().take(count).cloned() {
        // The account's first device never reads again; its second one changes much.
        held.push(open(&hub, &account.tokens[0]).await.expect("a socket").0);
        let (mut socket, _) = open(&hub, &account.tokens[1]).await.expect("a socket");
        let (hub, heard) = (hub.clone(), Arc::clone(&heard));
        work.spawn(async move {
            let note = "n".repeat(8000);
            for number in 0..changes {
                let put = json!({"t": "task", "op": "put", "task": {"id": format!("{}-1", account.person),
                                 "title": format!("{number}"), "note": note, "updated_ms": store::now_ms()}});
                if socket.send(Message::text(put.to_string())).await.is_err() {
                    break;
                }
                if number % 50 == 0 {
                    let mut http = Http::new(&hub);
                    let bearer = format!("Bearer {}", account.api);
                    let from = Instant::now();
                    if http
                        .ask("GET", "/api/v1/lists", &[("Authorization", &bearer)], Bytes::new())
                        .await
                        .is_ok()
                    {
                        heard.add(from);
                    }
                    tokio::time::sleep(Duration::from_millis(900)).await;
                }
            }
        });
    }
    while work.join_next().await.is_some() {}
    json!({"sockets_that_do_not_read": held.len(), "changes_each": changes,
           "seconds": start.elapsed().as_secs_f64(), "others_rest_ms": heard.wire()})
}

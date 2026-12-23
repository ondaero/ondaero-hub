// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub itself: the devices, their connections, and what they share (docs/protocol.md).
//!
//! What is kept is in the database (`db`); what is only of now (sockets, codes, limits) is in memory, behind one lock
//! that is held for plain work in memory alone, never across waiting: the compiler refuses a guard held over an
//! `await` in a request. Messages to a socket are queued to that socket's own writer (`live`).
//!
//! The order things are taken in, so that nothing waits in a circle: a database connection (`db()`, one at a time),
//! then a turn (`turn`, `mesh_turn`), then the lock. A method that gets `db` may take the other two; one that gets
//! `st` has the lock already and waits for nothing.
//!
//! The HTTP side (`http`) only reads requests and calls in here, so a dashboard can call the same methods.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::AbortHandle;

use crate::db::{Database, Db, OptionalExtension};
use crate::joining::{Grant, Invite, Join, Status, Tries, Window};
use crate::live::{Devices, Peer, Turn, Turns};
use crate::metrics::metrics;
use crate::pomodoro::{Phase, Pomodoro, Transition};
use crate::py::{self, Object};
use crate::storage::{Bucket, Kind, S3Config, Storage};
use crate::store::{Device, now_ms};
use crate::{PROTOCOL, VERSION, joining, tasks};

pub const KEEPALIVE: Duration = Duration::from_secs(25);
pub const RING_FRESH: Duration = Duration::from_secs(60);
pub const COMPUTERS: [&str; 3] = ["windows", "gnome", "other"];
pub const LEGACY_PHONE: &str = "legacy-phone";
/// How a cloud account's e-mail change went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailChange {
    None,
    /// A code went to the new address.
    Pending,
    Changed,
}

/// How a try at taking an account back went (`Hub::email_undo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailUndo {
    Done,
    /// No such link, or it ran out.
    Unknown,
    /// Another account has the old address by now.
    Taken,
}

/// The addresses an account's e-mail was changed from that may still take it back, the oldest first
/// (`person_state` `email_undo`): `[{hash, email, until_ms}]`.
async fn email_undos(db: &mut Db, person: &str) -> crate::db::Result<Vec<Value>> {
    let kept = mesh_get(db, &Mesh::Person(person.to_string()), "email_undo").await?;
    let Value::Array(kept) = kept else {
        return Ok(Vec::new());
    };
    let now = now_ms();
    Ok(kept
        .into_iter()
        .filter(|undo| undo["until_ms"].as_i64().is_some_and(|until| until > now))
        .collect())
}

/// The person and the address a link's `token` (`<person>.<secret>`) gives the account back to.
pub async fn email_undo_of(db: &mut Db, token: &str) -> crate::db::Result<Option<(String, String)>> {
    let Some((person, secret)) = token.split_once('.') else {
        return Ok(None);
    };
    let hash = crate::store::digest(secret);
    Ok(email_undos(db, person)
        .await?
        .iter()
        .find(|undo| undo["hash"] == hash.as_str())
        .and_then(|undo| Some((person.to_string(), undo["email"].as_str()?.to_string()))))
}

/// Where the code that deletes an account goes: its e-mail, but the first address that may still take it back if there
/// is one, so whoever changed the e-mail cannot also delete the account.
pub async fn deletion_address(db: &mut Db, person: &str) -> crate::db::Result<Option<String>> {
    if let Some(undo) = email_undos(db, person).await?.first() {
        return Ok(undo["email"].as_str().map(str::to_string));
    }
    let me = tasks::me_wire(db, person).await.map_err(db_error)?;
    Ok(me["email"].as_str().map(str::to_string))
}

/// What a device may tell the others (the battery is the hub's own business).
pub const FORWARDED: [&str; 3] = ["note", "call", "mixer"];
/// How long a device waits its turn when very many want the database at once.
const PATIENCE: Duration = Duration::from_secs(60);
pub const SETTINGS_MAX: usize = 32 * 1024;
/// Finished focus sessions kept for the statistics.
pub const FOCUS_DAYS: i64 = 60;
/// How long a device waits for a yes in one request (`GET /v1/joins/<id>?wait=`).
pub const JOIN_WAIT: f64 = 25.0;
/// A first-hub listener's queue: what does not fit is dropped.
pub const LEGACY_QUEUE: usize = 200;

/// The settings every device shares, as they start.
fn default_settings() -> Object {
    let Value::Object(settings) = json!({"focus_quiet": true, "battery_low": 20, "battery_full": 80}) else {
        unreachable!()
    };
    settings
}

/// What does not change while the hub runs.
#[derive(Clone, Debug)]
pub struct HubConfig {
    pub name: String,
    pub tls_port: u16,
    /// Of the hub's own certificate; empty only in tests without TLS.
    pub fingerprint: String,
    /// Where files and the Android app's builds are kept.
    pub data_dir: Option<PathBuf>,
    /// The bucket files are kept in; none: the data folder.
    pub s3: Option<S3Config>,
    /// The most bytes of files on their way (between devices, offered to people) at once.
    pub files_total: u64,
    /// The old shared token of protocol 1, while devices still move over.
    pub setup_token: Option<String>,
    /// The first hub's phone (MacroDroid), asked to reject a call when no phone app listens.
    pub phone_url: Option<String>,
    /// The hub's time zone: due times and "today" are in it.
    pub clock: tasks::Clock,
    /// Cloud mode (`None`: self-hosted): its address, sign-up and limits.
    pub cloud: Option<crate::config::Cloud>,
    pub calendar: crate::calendar::Settings,
}

pub use crate::live::Outgoing;

/// How often the hub does its regular work (`Hub::tidy`).
const TIDY: Duration = Duration::from_secs(30);

/// Hands an e-mail (to, subject, text) to a private, non-blocking delivery queue: whether it was taken (not that it
/// was delivered). The text may hold a code: never log it.
pub type MailSink = dyn Fn(&str, &str, &str) -> bool + Send + Sync;

/// Contact mail can carry one reply address, separate from the SMTP recipient.
pub type ReplyMailSink = dyn Fn(&str, &str, &str, Option<lettre::Address>) -> bool + Send + Sync;

pub struct LegacyListener {
    pub id: u64,
    pub name: String,
    pub queue: mpsc::Sender<Option<String>>,
}

#[derive(Clone, Debug)]
pub struct LegacyDevice {
    pub name: String,
    pub kind: String,
    pub battery: Option<i64>,
    pub charging: bool,
}

/// The devices that see one another: what one sends with `to` (a device id, `all`, `others`, …), their list, their
/// presence, media, shared settings, timer and focus log. Each person is a mesh of their own, `Person`, on every hub,
/// and nothing of the mesh crosses to another. `Hub` is all the devices of a self-hosted hub: what its owners manage
/// (`Hub::managed_by`), never what notes, commands or presence go to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Mesh {
    Hub,
    Person(String),
}

/// What the devices of one mesh share.
#[derive(Default)]
pub struct MeshState {
    pub settings: Object,
    pub focus_log: Vec<Value>,
    pub timer: Pomodoro,
    timer_task: Option<AbortHandle>,
}

impl MeshState {
    /// As kept: in `person_state` (a self-hosted hub's from before meshes were people's: the kv table).
    async fn load(db: &mut Db, mesh: &Mesh) -> crate::db::Result<MeshState> {
        let mut settings = default_settings();
        settings.extend(object(mesh_get(db, mesh, "settings").await?));
        let focus_log = match mesh_get(db, mesh, "focus_log").await? {
            Value::Array(entries) => entries,
            _ => Vec::new(),
        };
        Ok(MeshState {
            settings,
            focus_log,
            timer: Pomodoro::load(&object(mesh_get(db, mesh, "timer").await?)),
            timer_task: None,
        })
    }
}

pub(crate) async fn mesh_get(db: &mut Db, mesh: &Mesh, key: &str) -> crate::db::Result<Value> {
    match mesh {
        Mesh::Hub => db.get(key).await,
        Mesh::Person(person) => {
            let text: Option<String> = db
                .query_row(
                    "SELECT value FROM person_state WHERE person_id = ? AND key = ?",
                    [person.as_str(), key],
                    |row| row.get(0),
                )
                .await
                .optional()?;
            Ok(text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or(Value::Null))
        }
    }
}

pub(crate) async fn mesh_put(db: &mut Db, mesh: &Mesh, key: &str, value: &Value) -> crate::db::Result<()> {
    match mesh {
        Mesh::Hub => db.put(key, value).await,
        Mesh::Person(person) => {
            db.execute(
                "INSERT INTO person_state (person_id, key, value) VALUES (?, ?, ?) \
                 ON CONFLICT(person_id, key) DO UPDATE SET value = excluded.value",
                crate::params![person, key, py::dumps(value, true)],
            )
            .await?;
            Ok(())
        }
    }
}

/// A self-hosted hub's devices were one mesh, kept in the kv table; each person's are their own now. Once: the hub's
/// first person keeps all of it, the others the settings (the timer and the focus log were told to everyone, but are
/// not theirs). The old keys stay, for a hub that is put back to the version before.
async fn split_mesh(db: &mut Db, first: &str) -> crate::db::Result<()> {
    if db.get("mesh_split").await? == json!(true) {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    for key in ["settings", "focus_log", "timer"] {
        let kept = tx.get(key).await?;
        if kept.is_null() {
            continue;
        }
        tx.execute(
            "INSERT INTO person_state (person_id, key, value) \
             SELECT id, ?1, ?2 FROM users WHERE id = ?3 OR ?1 = 'settings' ON CONFLICT DO NOTHING",
            crate::params![key, py::dumps(&kept, true), first],
        )
        .await?;
    }
    tx.put("mesh_split", &json!(true)).await?;
    tx.commit().await
}

/// When a cloud account's new device first waited for a yes from its devices (`person_state` `recovery_ms`).
pub async fn recovery_since(db: &mut Db, person: &str) -> crate::db::Result<Option<i64>> {
    let kept = mesh_get(db, &Mesh::Person(person.to_string()), "recovery_ms").await?;
    Ok(kept.as_i64())
}

/// Starts (`Some`) or ends (`None`) a cloud account's wait for recovery.
pub async fn set_recovery(db: &mut Db, person: &str, since: Option<i64>) -> crate::db::Result<()> {
    match since {
        Some(since) => {
            let mesh = Mesh::Person(person.to_string());
            mesh_put(db, &mesh, "recovery_ms", &json!(since)).await
        }
        None => {
            db.execute(
                "DELETE FROM person_state WHERE person_id = ? AND key = 'recovery_ms'",
                [person],
            )
            .await?;
            Ok(())
        }
    }
}

pub struct State {
    /// Each mesh's shared state, loaded as it is first needed (`Hub::mesh_turn`).
    pub meshes: HashMap<Mesh, MeshState>,
    /// Each device's open sockets, by connection.
    pub sockets: HashMap<String, IndexMap<u64, Peer>>,
    pub devices: Devices,
    /// Devices whose battery or last-seen time is not in the database yet (`Hub::save_devices`).
    pub unsaved: HashSet<String>,
    /// Devices with an `assistant_chat` request still with the hosted assistant: one at a time each.
    assistant_busy: HashSet<String>,
    pub media: IndexMap<String, Value>,
    pub invites: IndexMap<String, Invite>,
    pub joins: HashMap<String, Join>,
    pub tries: Tries,
    /// E-mailed sign-in codes asked for, per address and per network address.
    pub email_codes: Window,
    pub pc_logins: HashMap<String, joining::PcLogin>,
    pub pc_ips: Window,
    pub guest_ips: Window,
    pub guest_total: Window,
    /// Files offered to other people, per person.
    pub transfers: Window,
    pub email_ips: Window,
    /// A cloud hub's mailed codes (six digits) and their limits.
    pub mailed: joining::MailedCodes,
    /// The name given at setup (kv `hub_name`), over the configured one.
    pub hub_name: Option<String>,
    /// The host each device last reached the hub at (its socket's `Host`), for the links of its invites.
    pub hosts: HashMap<String, String>,
    // The first hub's listeners, its devices, and what is replayed to a listener as it comes.
    pub legacy: Vec<LegacyListener>,
    pub legacy_phones: Vec<LegacyListener>,
    pub legacy_devices: IndexMap<String, LegacyDevice>,
    pub legacy_lines: IndexMap<String, String>,
    pub ringing: Option<(String, Instant)>,
    pub sent: u64,
    /// A cloud hub's people the operator blocked: their devices and tokens do not work.
    pub disabled: HashSet<String>,
    /// Whose the first hub's (protocol 1) devices and listeners are: the self-hosted hub's first person.
    pub legacy_person: Option<String>,
}

impl State {
    /// The devices of a mesh: a person's, or (`Mesh::Hub`) all of a self-hosted hub's.
    pub fn devices_in<'a>(&'a self, mesh: &'a Mesh) -> Box<dyn Iterator<Item = &'a Device> + 'a> {
        match mesh {
            Mesh::Hub => Box::new(self.devices.values()),
            Mesh::Person(person) => Box::new(self.devices.of(person)),
        }
    }

    /// Notes that a device is here now.
    pub fn seen(&mut self, device_id: &str) {
        if let Some(device) = self.devices.get_mut(device_id) {
            device.last_seen_ms = now_ms();
            self.unsaved.insert(device_id.to_string());
        }
    }

    /// A mesh's shared state, for whoever has its turn.
    pub fn mesh(&mut self, mesh: &Mesh) -> &mut MeshState {
        self.meshes.entry(mesh.clone()).or_default()
    }
}

pub struct Hub {
    pub config: HubConfig,
    pub database: Database,
    /// The files; none without a data folder.
    pub storage: Option<Storage>,
    state: Mutex<State>,
    turns: Turns,
    door: tokio::sync::Semaphore,
    /// Rung when the next reminder may be another one.
    reminders: Notify,
    /// Devices were not told something they should have been (`told`).
    behind: AtomicBool,
    stopping: AtomicBool,
    ids: AtomicU64,
    /// Room taken by uploads under way.
    pub uploads: crate::http::room::Uploads,
    invite_mail: std::sync::OnceLock<Arc<tasks::InviteMailSink>>,
    mail: std::sync::OnceLock<Arc<ReplyMailSink>>,
    /// Mails handed to the queue and mails it refused (full, or no mail set up), for the operator.
    pub mails_queued: AtomicU64,
    pub mails_refused: AtomicU64,
    hosted_assistant: std::sync::OnceLock<crate::hosted_openai::Hosted>,
    pub calendar: crate::calendar::Service,
    /// How many people use the hub, as last counted (`/v1/usage`).
    pub usage: Mutex<Option<(std::time::Instant, Value)>>,
}

/// A database error is logged and the work goes on, as far as it can.
/// A tasks error where only the database can fail (the device sync): as a database error, to be logged. Its
/// text says nothing of the task.
pub fn db_error(error: tasks::Error) -> crate::db::Error {
    match error {
        tasks::Error::Db(error) => error,
        _ => crate::db::Error::Shape("a task refused what only the database may".into()),
    }
}

pub fn logged<T: Default>(result: crate::db::Result<T>) -> T {
    result.unwrap_or_else(|error| {
        tracing::error!("database: {error}");
        T::default()
    })
}

/// The answer to an `assistant_chat` from a person the hosted assistant is not set up for: `invalid` if it carries
/// fields beyond `t`, `op`, `request_id` and `text` (such as a forged person), `not_configured` otherwise; nothing
/// without a usable `request_id`.
fn assistant_refusal(message: &Object) -> Option<Value> {
    let request_id = message
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 80)?;
    let error = if message
        .keys()
        .any(|key| !["t", "op", "request_id", "text"].contains(&key.as_str()))
    {
        "invalid"
    } else {
        "not_configured"
    };
    Some(json!({"t": "assistant_chat_result", "request_id": request_id, "ok": false, "error": error}))
}

/// A message as sockets get it.
fn text(message: &Value) -> Outgoing {
    Outgoing::Text(py::dumps(message, false).into())
}

fn object(value: Value) -> Object {
    match value {
        Value::Object(object) => object,
        _ => Object::new(),
    }
}

impl Hub {
    pub async fn new(database: Database, config: HubConfig) -> crate::db::Result<Arc<Hub>> {
        let storage = match (&config.data_dir, &config.s3) {
            (Some(data), None) => Some(Storage::new(data.clone(), None)),
            (Some(data), Some(s3)) => {
                let bucket = Bucket::new(s3.clone()).map_err(crate::db::Error::Shape)?;
                Some(Storage::new(data.clone(), Some(bucket)))
            }
            (None, _) => None,
        };
        let door = tokio::sync::Semaphore::new((database.connections().2 as usize / 2).max(1));
        let mut db = database.acquire().await?;
        crate::store::first_person(&mut db).await?;
        tasks::backfill_due(&mut db, &config.clock).await.map_err(db_error)?;
        let legacy_person = if config.cloud.is_none() {
            let first = db.first_user().await?;
            split_mesh(&mut db, &first).await?;
            Some(first)
        } else {
            None
        };
        let disabled: HashSet<String> = if config.cloud.is_some() {
            db.query_map("SELECT id FROM users WHERE disabled_ms IS NOT NULL", (), |row| {
                row.get(0)
            })
            .await?
            .into_iter()
            .collect()
        } else {
            HashSet::new()
        };
        let mut devices = Devices::default();
        for device in db.devices().await? {
            devices.insert(device);
        }
        let hub_name = match db.get("hub_name").await? {
            Value::String(name) if !name.trim().is_empty() => Some(name),
            _ => None,
        };
        let state = State {
            meshes: HashMap::new(),
            sockets: HashMap::new(),
            devices,
            unsaved: HashSet::new(),
            assistant_busy: HashSet::new(),
            media: IndexMap::new(),
            invites: IndexMap::new(),
            joins: HashMap::new(),
            tries: Tries::default(),
            email_codes: Window::new(joining::EMAIL_CODES_PER_ADDRESS, joining::EMAIL_CODES_SECONDS),
            pc_logins: HashMap::new(),
            pc_ips: Window::new(20, 300),
            guest_ips: Window::new(5, 3600),
            guest_total: Window::new(120, 3600),
            transfers: Window::new(60, 3600),
            email_ips: Window::new(joining::EMAIL_CODES_PER_IP, joining::EMAIL_CODES_SECONDS),
            mailed: joining::MailedCodes::default(),
            hub_name,
            hosts: HashMap::new(),
            legacy: Vec::new(),
            legacy_phones: Vec::new(),
            legacy_devices: IndexMap::new(),
            legacy_lines: IndexMap::new(),
            ringing: None,
            sent: 0,
            disabled,
            legacy_person,
        };
        let hub = Arc::new(Hub {
            calendar: crate::calendar::Service::new(config.calendar.clone()),
            usage: Mutex::new(None),
            config,
            database,
            storage,
            turns: Turns::default(),
            door,
            reminders: Notify::new(),
            behind: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            state: Mutex::new(state),
            ids: AtomicU64::new(1),
            uploads: Default::default(),
            invite_mail: std::sync::OnceLock::new(),
            mail: std::sync::OnceLock::new(),
            mails_queued: AtomicU64::new(0),
            mails_refused: AtomicU64::new(0),
            hosted_assistant: Default::default(),
        });
        hub.first_invite(&mut db).await;
        Ok(hub)
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        let from = Instant::now();
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        metrics().lock_wait.observe(from.elapsed());
        state
    }

    /// A connection to the database. One at a time (see `db`): what needs it gets it from its caller.
    pub async fn db(&self) -> crate::db::Result<Db> {
        let mut db = self.database.acquire().await?;
        db.idea_boards = self.cloud().and_then(tasks::IdeaBoards::configured);
        Ok(db)
    }

    /// As `db`, for a device's message: it waits for longer. Its socket is read no further meanwhile, so the device
    /// waits too; letting it go would only bring it back at once, with more to ask than its message.
    async fn db_patiently(&self) -> crate::db::Result<Db> {
        let until = Instant::now() + PATIENCE;
        loop {
            match self.db().await {
                Err(error) if error.is_busy() && Instant::now() < until && !self.stopping() => {}
                got => return got,
            }
        }
    }

    /// The way in for devices that connect: some at a time, so that thousands that come back at once leave database
    /// connections to those who are in. `None`: it took too long, or the hub stops.
    pub async fn way_in(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        tokio::time::timeout(PATIENCE, self.door.acquire()).await.ok()?.ok()
    }

    /// The turn to change `key` (see `live::Turns`).
    pub async fn turn(&self, key: &str) -> Turn {
        self.turns.take(key).await
    }

    /// The turn to change what a mesh shares, which is in memory from then on.
    pub async fn mesh_turn(&self, db: &mut Db, mesh: &Mesh) -> crate::db::Result<Turn> {
        let turn = match mesh {
            Mesh::Hub => self.turn("mesh").await,
            Mesh::Person(person) => self.turn(&format!("mesh:{person}")).await,
        };
        if !self.lock().meshes.contains_key(mesh) {
            let loaded = MeshState::load(db, mesh).await?;
            self.lock().meshes.insert(mesh.clone(), loaded);
        }
        Ok(turn)
    }

    /// What the devices should have been told and were not, as the database did not answer: they are let go once it
    /// does (`tidy`), connect again and get everything as it is.
    fn told<T: Default>(&self, result: crate::db::Result<T>) -> T {
        result.unwrap_or_else(|error| {
            tracing::error!("database: {error}");
            self.behind.store(true, Ordering::Relaxed);
            T::default()
        })
    }

    /// Installs a trusted non-blocking delivery adapter once. Production defaults to disabled.
    pub fn set_invite_mail_sink(&self, sink: Arc<tasks::InviteMailSink>) -> bool {
        self.invite_mail.set(sink).is_ok()
    }

    pub fn invite_email_available(&self) -> bool {
        self.invite_mail.get().is_some()
    }

    /// Installs the hub's own mail (person invites, sign-in codes) once. Without it there is no sign-in by e-mail.
    pub fn set_mail_sink(&self, sink: Arc<MailSink>) -> bool {
        self.set_mail_sink_with_reply_to(Arc::new(move |to, subject, text, _| sink(to, subject, text)))
    }

    pub fn set_mail_sink_with_reply_to(&self, sink: Arc<ReplyMailSink>) -> bool {
        self.mail.set(sink).is_ok()
    }

    /// Mail is set up: a device may sign in with a code by e-mail (`email_signin`).
    pub fn mail_available(&self) -> bool {
        self.mail.get().is_some()
    }

    /// The reviewers' sign-in, if `email` is its address.
    pub fn review(&self, email: &str) -> Option<&crate::config::Review> {
        self.cloud()?.review.as_ref().filter(|review| review.email == email)
    }

    /// Makes room for one more device of the reviewers' account: each review comes from a new phone, and nobody signs
    /// the old ones out. Those not connected go first, then the ones seen longest ago.
    pub async fn review_room(&self, db: &mut Db, person: &str, most: usize) -> crate::db::Result<()> {
        while db.count_devices_of(person).await? >= most.max(1) {
            let oldest = {
                let st = self.lock();
                st.devices
                    .of(person)
                    .min_by_key(|device| (st.sockets.contains_key(&device.id), device.last_seen_ms))
                    .map(|device| device.id.clone())
            };
            let Some(oldest) = oldest else { break };
            if !self.remove_device(db, &oldest, 4001, "removed").await? {
                break;
            }
        }
        Ok(())
    }

    /// Hands an e-mail to the queue: whether it was taken.
    pub fn send_mail(&self, to: &str, subject: &str, text: &str) -> bool {
        self.send_mail_with_reply_to(to, subject, text, None)
    }

    pub(crate) fn send_mail_with_reply_to(
        &self,
        to: &str,
        subject: &str,
        text: &str,
        reply_to: Option<lettre::Address>,
    ) -> bool {
        // Nobody reads the reviewers' address: nothing goes there.
        if self.review(to).is_some() {
            return true;
        }
        let taken = self.mail.get().is_some_and(|mail| mail(to, subject, text, reply_to));
        let counter = if taken { &self.mails_queued } else { &self.mails_refused };
        counter.fetch_add(1, Ordering::Relaxed);
        taken
    }

    async fn mail_invite(
        &self,
        db: &mut Db,
        actor: &tasks::Actor,
        shared: tasks::Shared<'_>,
        email: &str,
        role: &str,
    ) -> tasks::Result<()> {
        let app_url = self.cloud().map(|cloud| cloud.app_url.as_str());
        let queue = self.invite_mail.get().map(|queue| queue.as_ref());
        tasks::queue_email_invite(db, actor, shared, email, role, app_url, queue).await
    }

    /// An invitation to a list goes by e-mail too, so it reaches someone with no account yet: on a cloud hub with
    /// mail, from a person's own device (an API key or an assistant mails nobody).
    pub async fn mail_board_invite(
        &self,
        db: &mut Db,
        actor: &tasks::Actor,
        list: &str,
        email: &str,
        role: &str,
    ) -> tasks::Result<()> {
        if !self.is_cloud() || !self.invite_email_available() || !actor.principal.starts_with("device:") {
            return Ok(());
        }
        self.mail_invite(db, actor, tasks::Shared::List(list), email, role)
            .await
    }

    /// Cloud mode's settings, if the hub runs in it.
    pub fn cloud(&self) -> Option<&crate::config::Cloud> {
        self.config.cloud.as_ref()
    }

    pub fn is_cloud(&self) -> bool {
        self.config.cloud.is_some()
    }

    /// The hub's name: the one given at setup, else the configured one.
    pub fn name(&self, st: &State) -> String {
        st.hub_name.clone().unwrap_or_else(|| self.config.name.clone())
    }

    pub fn next_id(&self) -> u64 {
        self.ids.fetch_add(1, Ordering::Relaxed)
    }

    /// The timer's wake-up and the reminders, as the hub starts.
    pub async fn start(self: &Arc<Self>) -> crate::db::Result<()> {
        let mut db = self.db().await?;
        let pending = db
            .query_map("SELECT id FROM pending_file_removal", (), |row| row.get(0))
            .await?;
        self.remove_files(pending);
        // On a new database: from now on, not from when the first reminder is looked for.
        self.reminded_ms(&mut db).await?;
        // Each person's running timer, so it moves on while none of their devices is connected.
        let running: Vec<(String, String)> = db
            .query_map(
                "SELECT person_id, value FROM person_state WHERE key = 'timer'",
                (),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .await?;
        for (person, timer) in running {
            let kept = serde_json::from_str(&timer).unwrap_or(Value::Null);
            if Pomodoro::load(&object(kept)).ends_at_ms.is_some() {
                let mesh = Mesh::Person(person);
                let _turn = self.mesh_turn(&mut db, &mesh).await?;
                self.schedule_timer(&mut self.lock(), &mesh);
            }
        }
        drop(db);
        tokio::spawn(Arc::clone(self).remind());
        tokio::spawn(Arc::clone(self).tidy_often());
        Ok(())
    }

    // Who

    /// Whether the device's person may act for the whole hub (see every person invite, invite without a space):
    /// an owner device of a self-hosted hub. Nobody on a cloud hub.
    pub fn hub_owner(&self, device: &Device) -> bool {
        !self.is_cloud() && device.is_owner()
    }

    /// The mesh a device is in: its person's.
    pub fn mesh_of(&self, device: &Device) -> Mesh {
        Mesh::Person(device.user_id.clone())
    }

    /// The mesh of the first hub's devices and listeners (none on a cloud hub, where `Mesh::Hub` has no device).
    pub fn legacy_mesh(&self, st: &State) -> Mesh {
        st.legacy_person.clone().map_or(Mesh::Hub, Mesh::Person)
    }

    /// The devices `person`'s owner devices manage (let in, list, rename, remove): all of a self-hosted hub, on a
    /// cloud hub the person's own.
    pub fn managed_by(&self, person: &str) -> Mesh {
        if self.is_cloud() {
            Mesh::Person(person.to_string())
        } else {
            Mesh::Hub
        }
    }

    /// The mesh of the device `device_id` (a first hub's device, or one not known: the first hub's).
    pub fn mesh_of_id(&self, st: &State, device_id: &str) -> Mesh {
        st.devices
            .get(device_id)
            .map_or_else(|| self.legacy_mesh(st), |device| self.mesh_of(device))
    }

    /// The device a token belongs to.
    pub async fn device_of(&self, db: &mut Db, token: &str) -> crate::db::Result<Option<Device>> {
        if token.is_empty() {
            return Ok(None);
        }
        let Some(device) = db.device_by_token(token).await? else {
            return Ok(None);
        };
        let st = self.lock();
        if st.disabled.contains(&device.user_id) {
            return Ok(None);
        }
        Ok(Some(st.devices.get(&device.id).cloned().unwrap_or(device)))
    }

    pub fn is_setup(&self, token: &str) -> bool {
        match &self.config.setup_token {
            Some(setup) if !setup.is_empty() && !token.is_empty() => joining::same(token, setup),
            _ => false,
        }
    }

    /// Who this hub is, to anyone asking (`GET /v1/info`, the local network): nothing private.
    pub fn announcement(&self, st: &State) -> Value {
        if let Some(cloud) = self.cloud() {
            // The apps reach it at its https address, trusting the system's certificates: no fingerprint to pin.
            return json!({
                "ondaero": 1,
                "protocol": PROTOCOL,
                "version": VERSION,
                "name": self.name(st),
                "cloud": true,
                "signup": cloud.signup_open,
                "url": cloud.public_url,
                "port": self.config.tls_port,
                "fingerprint": "",
                "setup": false,
                "email_signin": true,
                "email_code_only": cloud.email_code_only,
                "qr_signin": true,
            });
        }
        json!({
            "ondaero": 1,
            "protocol": PROTOCOL,
            "version": VERSION,
            "name": self.name(st),
            "port": self.config.tls_port,
            "fingerprint": self.config.fingerprint,
            "setup": st.devices.is_empty(),
            "email_signin": self.mail_available(),
        })
    }

    /// The setup code of a hub with no devices (the first device's): kept across restarts, good once and for 24
    /// hours from when it was made, and made again when that has passed while the hub still has no devices. `None`
    /// once a device is in.
    pub async fn first_invite(&self, db: &mut Db) -> Option<String> {
        if self.is_cloud() {
            // A cloud hub is never set up from a device: nobody is its owner.
            return None;
        }
        if !self.lock().devices.is_empty() {
            if !logged(db.get("first_code").await).is_null() {
                logged(db.put("first_code", &Value::Null).await);
                logged(db.put("first_code_ms", &Value::Null).await);
            }
            self.lock().invites.retain(|_, invite| invite.grant != Grant::Setup);
            return None;
        }
        let now = now_ms();
        let made = py::int(Some(&logged(db.get("first_code_ms").await)));
        let (code, made) = match (logged(db.get("first_code").await), made) {
            (Value::String(code), Some(made))
                if !code.is_empty()
                    && made <= now + crate::store::CLOCK_AHEAD_MS
                    && now < made + joining::SETUP_CODE_MS =>
            {
                (code, made)
            }
            // None yet, run out, or one of a hub from before the 24 hours (when it was made is not known).
            _ => {
                let code = joining::new_code();
                logged(db.put("first_code", &json!(code)).await);
                logged(db.put("first_code_ms", &json!(now)).await);
                (code, now)
            }
        };
        let mut st = self.lock();
        st.invites
            .retain(|kept, invite| invite.grant != Grant::Setup || *kept == code);
        let left = (made + joining::SETUP_CODE_MS - now).clamp(0, joining::SETUP_CODE_MS) as u64;
        st.invites.insert(
            code.clone(),
            Invite {
                code: code.clone(),
                grant: Grant::Setup,
                role: "owner".into(),
                until: Some(Instant::now() + Duration::from_millis(left)),
            },
        );
        Some(code)
    }

    /// The codes that still work. A hub with no devices whose setup code ran out gets a new one.
    pub async fn live_invites(&self, db: &mut Db) -> Vec<Invite> {
        let now = Instant::now();
        let setup = {
            let mut st = self.lock();
            st.invites.retain(|_, invite| invite.live(now));
            st.devices.is_empty() && !st.invites.values().any(|invite| invite.grant == Grant::Setup)
        };
        if setup {
            self.first_invite(db).await;
        }
        self.lock().invites.values().cloned().collect()
    }

    /// The owner devices of a mesh.
    pub fn owners(&self, st: &State, mesh: &Mesh) -> Vec<String> {
        st.devices_in(mesh)
            .filter(|device| device.is_owner())
            .map(|device| device.id.clone())
            .collect()
    }

    pub fn to_owners(&self, st: &State, mesh: &Mesh, message: &Value) -> usize {
        self.owners(st, mesh)
            .iter()
            .map(|owner| self.send(st, &self.mesh_of_id(st, owner), message, owner, None, None))
            .sum()
    }

    /// The devices of a mesh, as devices list them (with the first hub's, for whose they are).
    pub fn device_list(&self, st: &State, mesh: &Mesh) -> Vec<Value> {
        let mut listed: Vec<Value> = st
            .devices_in(mesh)
            .map(|device| {
                let mut shown = device.public(st.sockets.contains_key(&device.id));
                if *mesh == Mesh::Hub {
                    shown["person_id"] = json!(device.user_id);
                }
                shown
            })
            .collect();
        if *mesh != Mesh::Hub && *mesh != self.legacy_mesh(st) {
            return listed;
        }
        for (key, legacy) in &st.legacy_devices {
            listed.push(json!({
                "id": key,
                "name": legacy.name,
                "kind": legacy.kind,
                "battery": legacy.battery,
                "charging": legacy.charging,
                "online": true,
                "last_seen_ms": 0,
                "legacy": true,
            }));
        }
        listed
    }

    /// What is playing on the devices of a mesh, by device.
    pub fn media_of(&self, st: &State, mesh: &Mesh) -> Object {
        st.devices_in(mesh)
            .filter_map(|device| Some((device.id.clone(), st.media.get(&device.id)?.clone())))
            .collect()
    }

    // Sending

    /// `message` to the devices of `mesh` that `to` names (a device's id, "all", "others", "computers",
    /// "phones"): how many sockets it went to. A `command` goes only to devices that run it (those that said which
    /// commands they run). A device of another mesh is never reached, even by its id.
    pub fn send(
        &self,
        st: &State,
        mesh: &Mesh,
        message: &Value,
        to: &str,
        sender: Option<&str>,
        command: Option<&str>,
    ) -> usize {
        let data = text(message);
        let mut count = 0;
        for device in st.devices_in(mesh) {
            let Some(peers) = st.sockets.get(&device.id) else {
                continue;
            };
            if !addressed(mesh, &self.mesh_of(device), device, to, sender) {
                continue;
            }
            if let (Some(command), Some(accepts)) = (command, &device.accepts)
                && !accepts.iter().any(|name| name == command)
            {
                continue;
            }
            count += peers.values().filter(|peer| peer.send(data.clone())).count();
        }
        count
    }

    pub fn legacy_send(&self, st: &mut State, line: &str, replay_key: Option<&str>) {
        if let Some(key) = replay_key {
            st.legacy_lines.insert(key.to_string(), line.to_string());
        }
        for listener in &st.legacy {
            let _ = listener.queue.try_send(Some(line.to_string()));
        }
        st.sent += 1;
    }

    /// A device's presence, battery or name changed: the devices of its mesh hear of it.
    pub fn device_changed(&self, st: &State, device_id: &str) {
        let Some(device) = st.devices.get(device_id) else {
            return;
        };
        let listed = device.public(st.sockets.contains_key(device_id));
        self.send(
            st,
            &self.mesh_of(device),
            &json!({"t": "device", "device": listed}),
            "all",
            None,
            None,
        );
    }

    // The timer: one for each mesh

    pub async fn timer_changed(self: &Arc<Self>, db: &mut Db, mesh: &Mesh, transition: Option<Transition>) {
        let dump = self.lock().mesh(mesh).timer.dump();
        logged(mesh_put(db, mesh, "timer", &dump).await);
        let mut st = self.lock();
        let mut message = json!({"t": "timer", "state": st.mesh(mesh).timer.state(now_ms())});
        if let Some((finished, next)) = transition {
            message["finished"] = json!(finished.as_str());
            message["next"] = json!(next.as_str());
        }
        self.send(&st, mesh, &message, "all", None, None);
        self.schedule_timer(&mut st, mesh);
    }

    fn schedule_timer(self: &Arc<Self>, st: &mut State, mesh: &Mesh) {
        let state = st.mesh(mesh);
        if let Some(task) = state.timer_task.take() {
            task.abort();
        }
        if let Some(at) = state.timer.ends_at_ms {
            let hub = Arc::clone(self);
            let woken = mesh.clone();
            state.timer_task = Some(
                tokio::spawn(async move {
                    sleep_until_ms(at).await;
                    // On its own: scheduling the next one ends this task, not the change it makes.
                    tokio::spawn(hub.timer_wake(woken));
                })
                .abort_handle(),
            );
        }
    }

    async fn timer_wake(self: Arc<Self>, mesh: Mesh) {
        let mut tries = 0;
        let mut db = loop {
            match self.db().await {
                Ok(db) => break db,
                Err(error) if tries < 60 => {
                    tries += 1;
                    tracing::warn!("a timer waits for the database: {error}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Err(_) => return,
            }
        };
        let Ok(_turn) = self.mesh_turn(&mut db, &mesh).await else {
            return;
        };
        let (lasted, transition) = {
            let mut st = self.lock();
            let state = st.mesh(&mesh);
            (state.timer.duration_ms, state.timer.tick(now_ms()))
        };
        if let Some(transition) = transition {
            if transition.0 == Phase::Focus {
                self.focus_done(&mut db, &mesh, lasted).await;
            }
            self.timer_changed(&mut db, &mesh, Some(transition)).await;
        }
    }

    /// A focus session ran to its end: kept for the statistics, and told.
    pub async fn focus_done(&self, db: &mut Db, mesh: &Mesh, lasted_ms: i64) {
        let now = now_ms();
        let entry = json!({"end_ms": now, "minutes": py::round(lasted_ms as f64 / 60_000.0).max(1)});
        let since = now - FOCUS_DAYS * 24 * 3600 * 1000;
        let log = {
            let mut st = self.lock();
            let state = st.mesh(mesh);
            state.focus_log.retain(|kept| {
                kept.get("end_ms")
                    .and_then(Value::as_i64)
                    .is_some_and(|end| end >= since)
            });
            state.focus_log.push(entry.clone());
            Value::Array(state.focus_log.clone())
        };
        logged(mesh_put(db, mesh, "focus_log", &log).await);
        let told = json!({"t": "focus_log", "entry": entry});
        self.send(&self.lock(), mesh, &told, "all", None, None);
    }

    // Shared settings: each key's last word wins.

    pub async fn settings_changed(&self, db: &mut Db, mesh: &Mesh, data: &Object) -> crate::db::Result<()> {
        let _turn = self.mesh_turn(db, mesh).await?;
        let mut merged = self.lock().mesh(mesh).settings.clone();
        merged.extend(data.clone());
        let merged = Value::Object(merged);
        if py::dumps(&merged, true).len() > SETTINGS_MAX {
            return Ok(());
        }
        mesh_put(db, mesh, "settings", &merged).await?;
        let mut st = self.lock();
        let told = json!({"t": "settings", "data": merged});
        self.send(&st, mesh, &told, "all", None, None);
        st.mesh(mesh).settings = object(merged);
        Ok(())
    }

    // What the hub itself tells: a low battery, a task's reminder.

    /// A note from Ondaero to every device of the mesh but the one it is about (over both the sockets and, in the
    /// first hub's mesh, the first hub). `title` and `text` are English; `code` and `args` let each device word it in its
    /// own language.
    #[allow(clippy::too_many_arguments)]
    pub fn alert(
        &self,
        st: &State,
        mesh: &Mesh,
        title: &str,
        text: &str,
        about: Option<&Device>,
        code: &str,
        args: Value,
    ) {
        let mut data = json!({"app": "Ondaero", "title": title, "text": text});
        if !code.is_empty() {
            data["code"] = json!(code);
            data["args"] = args;
        }
        let about_id = about.map(|device| device.id.as_str());
        self.send(
            st,
            mesh,
            &json!({"t": "event", "from": "hub", "kind": "note", "data": data}),
            "others",
            about_id,
            None,
        );
        if *mesh != self.legacy_mesh(st) {
            return;
        }
        let line = format!(
            "/note?{}",
            py::urlencode([("app", "Ondaero"), ("title", title), ("text", text)])
        );
        for listener in &st.legacy {
            if about.is_some_and(|device| device.name == listener.name) {
                continue;
            }
            let _ = listener.queue.try_send(Some(line.clone()));
        }
    }

    fn battery_news(&self, st: &mut State, device: &Device, before: Option<i64>, level: i64, charging: bool) {
        let mesh = self.mesh_of(device);
        let settings = &st.mesh(&mesh).settings;
        let low = py::int_or(settings, "battery_low", 0);
        let full = py::int_or(settings, "battery_full", 0);
        let args = json!({"device": device.name, "level": level});
        if low != 0 && !charging && level <= low && before.is_none_or(|before| before > low) {
            let text = format!("{}: {level}% left", device.name);
            self.alert(st, &mesh, "Battery low", &text, Some(device), "battery_low", args);
        } else if full != 0 && charging && before.is_some_and(|before| before < full) && full <= level {
            let text = format!("{}: {level}%, you can unplug it", device.name);
            self.alert(st, &mesh, "Charged", &text, Some(device), "battery_full", args);
        }
    }

    /// A task changed: the next reminder may be another one.
    pub fn reminders_changed(&self) {
        self.reminders.notify_one();
    }

    /// Waits for the next reminder (a task's own, else its due time) and sends each as it comes. What came due
    /// while the hub was off is sent as it starts.
    async fn remind(self: Arc<Self>) {
        loop {
            match self.next_reminder().await {
                Ok(None) => self.reminders.notified().await,
                Ok(Some(at)) => {
                    tokio::select! {
                        () = sleep_until_ms(at) => {}
                        () = self.reminders.notified() => continue,
                    }
                    if let Err(error) = self.remind_due().await {
                        tracing::error!("reminders wait for the database: {error}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
                Err(error) => {
                    tracing::error!("reminders wait for the database: {error}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }

    /// Up to when reminders went out (kv `reminded_ms`): those after it are still to come.
    async fn reminded_ms(&self, db: &mut Db) -> crate::db::Result<i64> {
        if let Some(last) = py::int(Some(&db.get("reminded_ms").await?)) {
            return Ok(last);
        }
        let now = now_ms();
        db.put("reminded_ms", &json!(now)).await?;
        Ok(now)
    }

    async fn next_reminder(&self) -> crate::db::Result<Option<i64>> {
        let mut db = self.db().await?;
        let last = self.reminded_ms(&mut db).await?;
        tasks::next_reminder(&mut db, last).await
    }

    /// Sends what came due. It is noted as sent before it goes out, in one transaction that only one hub at a time
    /// has: a reminder never goes out twice, whatever stops in between.
    pub async fn remind_due(&self) -> crate::db::Result<()> {
        let mut db = self.db().await?;
        let mut tx = db.begin().await?;
        tx.exclusive("ondaero-hub-reminders").await?;
        let last = self.reminded_ms(&mut tx).await?;
        let now = now_ms();
        let (upto, due) = tasks::reminders_between(&mut tx, last, now).await?;
        let (mut notes, mut moved) = (Vec::new(), Vec::new());
        for (at, task) in due {
            let (people, first) = self.reminded_people(&mut tx, &task).await?;
            let devices = self.reached(&people, first);
            // A daily one at 9:00 stays at 9:00 where the person who set it is.
            let setter = task.remind_by.as_deref().unwrap_or(&task.created_by);
            let clock = &tasks::clock_of(&mut tx, &self.config.clock, setter)
                .await
                .map_err(db_error)?;
            // A repeating reminder moved on: the devices learn its next time.
            moved.extend(
                tasks::reminded(&mut tx, clock, &task, at, now, devices)
                    .await
                    .map_err(db_error)?,
            );
            notes.push((task, people, first));
        }
        tx.put("reminded_ms", &json!(upto)).await?;
        tx.commit().await?;
        for (task, people, first) in &notes {
            self.remind_of(task, people, *first);
        }
        for task in &moved {
            let told = json!({"t": "task", "op": "put", "task": task.wire()});
            self.send_space(&mut db, &task.space_id, &told).await;
        }
        Ok(())
    }

    /// Whom a reminder rings for, and whether the hub's first person (whose the first hub's listeners are) is one.
    async fn reminded_people(&self, db: &mut Db, task: &tasks::Task) -> crate::db::Result<(Vec<String>, bool)> {
        let people = tasks::reminded_people(db, task).await.map_err(db_error)?;
        let listening = !self.lock().legacy.is_empty();
        let first = listening && people.contains(&db.first_user().await?);
        Ok((people, first))
    }

    /// How many sockets and listeners a reminder for them goes to.
    fn reached(&self, people: &[String], first: bool) -> usize {
        let st = self.lock();
        let sockets: usize = people
            .iter()
            .flat_map(|person| st.devices.of(person))
            .filter_map(|device| st.sockets.get(&device.id))
            .map(IndexMap::len)
            .sum();
        sockets + if first { st.legacy.len() } else { 0 }
    }

    /// A reminder to the devices of the people it rings for (`tasks::reminded_people`; and the first hub's listeners, if the hub's
    /// first person is one of them): to how many it went.
    fn remind_of(&self, task: &tasks::Task, people: &[String], first: bool) {
        let title = task.title.as_str();
        let data = json!({"app": "Ondaero", "title": "Reminder", "text": title, "code": "reminder",
                          "args": {"title": title, "task_id": task.id}});
        let st = self.lock();
        let told = json!({"t": "event", "from": "hub", "kind": "note", "data": data});
        self.send_users(&st, people, &told);
        metrics().reminders.fetch_add(1, Ordering::Relaxed);
        if first {
            let line = format!(
                "/note?{}",
                py::urlencode([("app", "Ondaero"), ("title", "Reminder"), ("text", title)])
            );
            for listener in &st.legacy {
                let _ = listener.queue.try_send(Some(line.clone()));
            }
        }
    }

    // Cleaning, and what is written now and then

    async fn tidy_often(self: Arc<Self>) {
        let mut every = tokio::time::interval(TIDY);
        let mut round: u32 = 0;
        every.tick().await;
        loop {
            every.tick().await;
            if let Err(error) = self.tidy().await {
                tracing::warn!("the regular work waits for the database: {error}");
            }
            // Every ten minutes or so.
            if round.is_multiple_of(20) {
                let forgotten = async { tasks::forget_old(&mut self.db().await?).await.map_err(db_error) };
                if let Err(error) = forgotten.await {
                    tracing::warn!("old rows wait for the database: {error}");
                }
            }
            round = round.wrapping_add(1);
        }
    }

    /// What the hub does every half a minute: keeps the devices' battery and when they were last seen, lets go of those
    /// that missed something while the database did not answer, forgets the shared state of people who are away.
    pub async fn tidy(&self) -> crate::db::Result<()> {
        let mut db = self.db().await?;
        self.save_devices(&mut db).await?;
        db.query_row("SELECT 1", (), |_| Ok(())).await?;
        if self.behind.swap(false, Ordering::Relaxed) {
            tracing::warn!("devices missed something while the database was away: they connect again");
            self.close_all(1012, "resync");
        }
        let away: Vec<String> = {
            let st = self.lock();
            let here = |person: &String| st.devices.of(person).any(|device| st.sockets.contains_key(&device.id));
            st.meshes
                .iter()
                .filter_map(|(mesh, state)| match mesh {
                    Mesh::Person(person) if state.timer.ends_at_ms.is_none() && !here(person) => Some(person.clone()),
                    _ => None,
                })
                .collect()
        };
        for person in away {
            if let Some(_turn) = self.turns.try_take(&format!("mesh:{person}")) {
                let mut st = self.lock();
                let mesh = Mesh::Person(person);
                if st.mesh(&mesh).timer.ends_at_ms.is_none() {
                    st.meshes.remove(&mesh);
                }
            }
        }
        Ok(())
    }

    /// Writes the battery and last-seen times that changed since the last time.
    pub async fn save_devices(&self, db: &mut Db) -> crate::db::Result<()> {
        let mut unsaved: Vec<String> = std::mem::take(&mut self.lock().unsaved).into_iter().collect();
        // Always in the same order: two that write at once never wait for each other in a circle.
        unsaved.sort();
        for part in unsaved.chunks(200) {
            let saved = async {
                let mut tx = db.begin().await?;
                for id in part {
                    let Some(device) = self.lock().devices.get(id).cloned() else {
                        continue;
                    };
                    tx.save_device(&device).await?;
                }
                tx.commit().await
            }
            .await;
            if let Err(error) = saved {
                self.lock().unsaved.extend(unsaved);
                return Err(error);
            }
        }
        Ok(())
    }

    /// Closes every socket.
    fn close_all(&self, code: u16, reason: &'static str) {
        let st = self.lock();
        for peer in st.sockets.values().flat_map(|peers| peers.values()) {
            peer.send(Outgoing::Close(code, reason));
        }
    }

    /// Lets one device go: it connects again and gets everything as it is.
    fn close_device(&self, device_id: &str, code: u16, reason: &'static str) {
        let st = self.lock();
        for peer in st.sockets.get(device_id).into_iter().flat_map(|peers| peers.values()) {
            peer.send(Outgoing::Close(code, reason));
        }
    }

    // What a device says over its socket

    pub(crate) fn configure_hosted_assistant(&self, plain: bool) -> Result<(), &'static str> {
        if let Some(hosted) = crate::hosted_openai::Hosted::from_systemd(plain)? {
            self.hosted_assistant
                .set(hosted)
                .map_err(|_| "hosted assistant already configured")?;
        }
        Ok(())
    }

    /// Whether the hosted assistant is set up for this device's person (`welcome.team_capabilities.assistant_chat`).
    pub fn hosted_assistant_for(&self, user_id: &str) -> bool {
        self.hosted_assistant.get().is_some_and(|hosted| hosted.owns(user_id))
    }

    /// An `assistant_chat` for the hosted assistant, if it is set up for this device's person (else `false`, and
    /// the message is refused as any other). The provider may take seconds: it is asked in a task of its own, so
    /// the device's socket keeps reading (and answering pings), and the answer goes to the device when it comes.
    /// One request per device at a time; another meanwhile gets `busy`.
    fn ask_hosted_assistant(self: &Arc<Self>, device_id: &str, message: &Object) -> bool {
        let Some(hosted) = self.hosted_assistant.get() else {
            return false;
        };
        let mut st = self.lock();
        let Some(owner) = st
            .devices
            .get(device_id)
            .filter(|device| hosted.owns(&device.user_id))
            .map(|device| device.user_id.clone())
        else {
            return false;
        };
        if !st.assistant_busy.insert(device_id.to_owned()) {
            if let Some(request_id) = message
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 80)
            {
                let busy =
                    json!({"t": "assistant_chat_result", "request_id": request_id, "ok": false, "error": "busy"});
                self.send_device(&st, device_id, &busy);
            }
            return true;
        }
        drop(st);
        /// Frees the device for its next request however the task ends (an answer, a panic, the hub stopping).
        struct InFlight(Arc<Hub>, String);
        impl Drop for InFlight {
            fn drop(&mut self) {
                self.0.lock().assistant_busy.remove(&self.1);
            }
        }
        let in_flight = InFlight(Arc::clone(self), device_id.to_owned());
        let message = message.clone();
        tokio::spawn(async move {
            let Some(hosted) = in_flight.0.hosted_assistant.get() else {
                return;
            };
            let answer = hosted.handle(&message).await;
            let (hub, device_id) = (Arc::clone(&in_flight.0), in_flight.1.clone());
            drop(in_flight);
            let Some(answer) = answer else {
                return;
            };
            let st = hub.lock();
            // Still the same person's device (it may have been removed meanwhile).
            if st.devices.get(&device_id).is_some_and(|device| device.user_id == owner) {
                hub.send_device(&st, &device_id, &answer);
            }
        });
        true
    }

    pub async fn received(self: &Arc<Self>, device_id: &str, message: Object) {
        metrics().received.fetch_add(1, Ordering::Relaxed);
        let Some(Value::String(kind)) = message.get("t") else {
            return;
        };
        if kind == "assistant_chat" && self.ask_hosted_assistant(device_id, &message) {
            return;
        }
        let Some(device) = self.lock().devices.get(device_id).cloned() else {
            return;
        };
        let mesh = self.mesh_of(&device);
        match kind.as_str() {
            // What only passes through memory.
            "command" => {
                let ask_phone = self.command(&mut self.lock(), &device, &message);
                // Asking the first hub's phone waits on the network.
                if let Some((name, sent)) = ask_phone {
                    let reached = self.tell_phone().await;
                    if name == "reject" {
                        self.call_ended(&mut self.lock(), &mesh);
                    }
                    tracing::info!("a device asks {name} ({} sent)", sent + usize::from(reached));
                }
            }
            "media" => {
                let mut st = self.lock();
                let data = match message.get("data") {
                    Some(Value::Object(data)) if py::truthy_of(data, "title") => {
                        let mut data = data.clone();
                        let at = py::int_or(&data, "at_ms", now_ms());
                        data.insert("at_ms".into(), json!(at));
                        let data = Value::Object(data);
                        st.media.insert(device.id.clone(), data.clone());
                        data
                    }
                    _ => {
                        st.media.shift_remove(&device.id);
                        Value::Null
                    }
                };
                let told = json!({"t": "media", "device": device.id, "data": data});
                self.send(&st, &mesh, &told, "others", Some(&device.id), None);
            }
            "assistant_chat" => {
                // Not the person the hosted assistant is set up for (or none is): refused, and nothing kept.
                if let Some(refusal) = assistant_refusal(&message) {
                    self.send_device(&self.lock(), &device.id, &refusal);
                }
            }
            kind => {
                if let Err(error) = self.received_to_keep(kind, &device, &mesh, &message).await {
                    // It was not kept: the device connects again, sees that, and sends it again.
                    tracing::error!("database: {error}");
                    self.close_device(device_id, 1013, "try again");
                }
            }
        }
    }

    /// The messages that read or change the database.
    async fn received_to_keep(
        self: &Arc<Self>,
        kind: &str,
        device: &Device,
        mesh: &Mesh,
        message: &Object,
    ) -> crate::db::Result<()> {
        let mut db = self.db_patiently().await?;
        let db = &mut db;
        match kind {
            "routine" => {
                crate::routines::handle(self, db, device, message).await?;
            }
            "event" => {
                let data = match message.get("data") {
                    Some(Value::Object(data)) => data.clone(),
                    Some(data) if py::truthy(data) => return Ok(()),
                    _ => Object::new(),
                };
                let kind = py::text_of(message, "kind", "");
                if kind == "battery" {
                    // Its news depend on the shared settings.
                    let _turn = self.mesh_turn(db, mesh).await?;
                    self.event(&mut self.lock(), device, &kind, &data);
                } else {
                    self.event(&mut self.lock(), device, &kind, &data);
                }
            }
            "settings" => {
                if let Some(Value::Object(data)) = message.get("data") {
                    self.settings_changed(db, mesh, data).await?;
                }
            }
            "hello" => {
                // What the device is and which commands it runs (devices show them; others are not sent to it).
                let platform = py::clean(&py::text_of(message, "platform", ""), 60);
                let app_version = py::clean(&py::text_of(message, "app_version", ""), 20);
                if self.is_cloud()
                    && let Some(zone) = message.get("tz").and_then(Value::as_str)
                    && tasks::valid_time_zone(zone)
                {
                    tasks::set_time_zone(db, &device.user_id, zone)
                        .await
                        .map_err(db_error)?;
                }
                if (&platform, &app_version) != (&device.platform, &device.app_version) {
                    db.describe(&device.id, &platform, &app_version).await?;
                }
                // One signed in before it said so: known again the next time.
                db.note_install(device, &py::text_of(message, "install", "")).await?;
                let mut st = self.lock();
                if let Some(kept) = st.devices.get_mut(&device.id) {
                    (kept.platform, kept.app_version) = (platform, app_version);
                    if let Some(Value::Array(accepts)) = message.get("accepts") {
                        kept.accepts = Some(
                            accepts
                                .iter()
                                .take(50)
                                .map(|name| py::cut(&py::text(name), 20))
                                .collect(),
                        );
                    }
                }
                self.device_changed(&st, &device.id);
            }
            "timer" => {
                let args = match message.get("args") {
                    Some(Value::Object(args)) => args.clone(),
                    _ => Object::new(),
                };
                let action = py::text_of(message, "action", "");
                let _turn = self.mesh_turn(db, mesh).await?;
                let transition = self.lock().mesh(mesh).timer.apply(&action, &args, now_ms());
                self.timer_changed(db, mesh, transition).await;
            }
            "task" => self.task(db, device, message).await?,
            "team" => {
                self.team(db, device, message).await;
                if matches!(
                    message.get("op").and_then(Value::as_str),
                    Some("space_delete" | "member_remove")
                ) {
                    self.reminders_changed();
                }
            }
            "profile" => self.profile(db, device, message).await,
            "comment" => self.comment(db, device, message).await?,
            "comments" => {
                let task_id = py::text_of(message, "task_id", "");
                let items = tasks::comments_of(db, &device.user_id, &task_id).await;
                let reply = match items.map_err(db_error)? {
                    Some(items) => json!({"t": "comments", "task_id": task_id, "items": items}),
                    None => json!({"t": "comments", "task_id": task_id, "items": [], "error": "not_found"}),
                };
                self.send_device(&self.lock(), &device.id, &reply);
            }
            "list" => {
                let put = match message.get("list") {
                    Some(Value::Object(list)) => list.clone(),
                    _ => Object::new(),
                };
                match message.get("op").and_then(Value::as_str) {
                    Some("put") => {
                        let kept = tasks::device_list_put(db, &device.user_id, &put).await;
                        if let Some(list) = kept.map_err(db_error)? {
                            self.list_put(db, &list).await;
                        }
                    }
                    Some("delete") => self.device_list_delete(db, device, message).await,
                    _ => {}
                }
            }
            "rename" => {
                let name = py::clean(&py::text_of(message, "name", ""), 40);
                if !name.is_empty() {
                    db.rename_device(&device.id, &name).await?;
                    if let Some(kept) = self.lock().devices.get_mut(&device.id) {
                        kept.name = name;
                    }
                }
                self.device_changed(&self.lock(), &device.id);
            }
            _ => {}
        }
        Ok(())
    }

    /// A command from `device` to others; `Some((name, sent))` when the first hub's phone is still to be asked.
    async fn team(self: &Arc<Self>, db: &mut Db, device: &Device, message: &Object) {
        let Some(request_id) = message
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
        else {
            return;
        };
        let op = message.get("op").and_then(Value::as_str).unwrap_or("");
        let actor = tasks::device_actor(&device.user_id);
        let field = |key| {
            message
                .get(key)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 400)
                .ok_or_else(|| tasks::invalid(key, "a non-empty string is needed"))
        };
        let result: tasks::Result<Value> = async {
            match op {
                "plan_list" => {
                    let plan: Vec<Value> = tasks::personal_plan(db, &actor)
                        .await?
                        .into_iter()
                        .map(|(task_id, day)| json!({"task_id":task_id,"day":day}))
                        .collect();
                    Ok(json!(plan))
                }
                "layout_set" => {
                    let event = tasks::set_layout(db, &actor, field("list_id")?, field("layout")?).await?;
                    self.send_users(&self.lock(), std::slice::from_ref(&actor.user_id), &event);
                    Ok(event)
                }
                "sort_set" => {
                    let event = tasks::set_sort(db, &actor, field("view")?, field("sort")?).await?;
                    self.send_users(&self.lock(), std::slice::from_ref(&actor.user_id), &event);
                    Ok(event)
                }
                "day_rank_set" => {
                    let rank = match message.get("rank") {
                        Some(Value::Null) => None,
                        Some(Value::String(rank)) => Some(rank.as_str()),
                        _ => return Err(tasks::invalid("rank", "provide a rank or null")),
                    };
                    let event = tasks::set_day_rank(db, &actor, field("task_id")?, rank).await?;
                    self.send_users(&self.lock(), std::slice::from_ref(&actor.user_id), &event);
                    Ok(event)
                }
                "task_move" => {
                    let place = tasks::Place::of(message)?;
                    let changed = tasks::move_task(db, &actor, field("task_id")?, &place).await?;
                    if !changed.same {
                        self.task_changed(db, &changed).await;
                    }
                    Ok(json!({"task": changed.task.wire()}))
                }
                "plan_set" => {
                    let task_id = field("task_id")?;
                    let day = match message.get("day") {
                        Some(Value::Null) => None,
                        Some(Value::String(day)) => Some(day.as_str()),
                        _ => return Err(tasks::invalid("day", "provide a date or null")),
                    };
                    tasks::set_personal_plan(db, &actor, task_id, day).await?;
                    self.send_users(
                        &self.lock(),
                        std::slice::from_ref(&actor.user_id),
                        &json!({"t":"team_plan_changed","task_id":task_id,"day":day}),
                    );
                    Ok(json!({"task_id":task_id,"day":day}))
                }

                "space_preview" => tasks::space_preview(db, &actor, field("space_id")?).await,
                "space_rename" => {
                    let space = field("space_id")?;
                    let name = tasks::rename_space(db, &actor, space, field("name")?).await?;
                    for person in tasks::members(db, space).await? {
                        if let Some(member) = tasks::member_wire(db, space, &person).await? {
                            self.send_users(
                                &self.lock(),
                                &[person],
                                &json!({"t":"space","op":"put","space":{"id":space,"name":name,"role":member["role"]}}),
                            );
                        }
                    }
                    Ok(json!({"space_id":space}))
                }
                "space_delete" => {
                    let space = field("space_id")?;
                    let removed = tasks::delete_space(db, &actor, space, field("name")?, field("revision")?).await?;
                    let owners: Vec<_> = removed
                        .recipients
                        .iter()
                        .filter(|(_, scope)| scope == space)
                        .map(|(p, _)| p.clone())
                        .collect();
                    for list in &removed.lists {
                        self.notify_removed_list(&self.lock(), list, &owners);
                        self.remove_files(list.attachments.clone());
                    }
                    for (person, scope) in removed.recipients {
                        if scope != space {
                            continue;
                        }
                        self.send_users(
                            &self.lock(),
                            std::slice::from_ref(&person),
                            &json!({"t":"member","op":"delete","space_id":scope,"person_id":person}),
                        );
                    }
                    self.transfers_check(db).await;
                    Ok(json!({"space_id":space}))
                }
                "space_create" => {
                    let mut caller = tasks::device_actor(&device.user_id);
                    caller.principal = format!("device:{}", device.id);
                    let (space, list, replayed) =
                        tasks::create_space_once(db, &caller, field("name")?, Some(request_id)).await?;
                    if !replayed {
                        self.member_put(db, &space, &actor.user_id, true).await;
                    }
                    Ok(json!({"space_id": space, "list": list.wire()}))
                }
                "invite_email" => {
                    let space = tasks::Shared::Space(field("space_id")?);
                    self.mail_invite(db, &actor, space, field("email")?, field("role")?)
                        .await?;
                    Ok(json!({"status":"queued"}))
                }
                "invite_email_claim" => {
                    let (space, joined) = tasks::claim_email_invite(db, &actor, field("code")?).await?;
                    if joined {
                        self.member_put(db, &space, &actor.user_id, true).await;
                    }
                    Ok(json!({"space_id":space,"joined":joined}))
                }

                "board_invite_create" => {
                    if let Some(user) = tasks::board_invite(
                        db,
                        &actor,
                        field("list_id")?,
                        message.get("person_id").and_then(Value::as_str),
                        message.get("email").and_then(Value::as_str),
                        field("role")?,
                    )
                    .await?
                    {
                        self.send_users(&self.lock(), &[user], &json!({"t":"team_invites_changed"}));
                    }
                    if let Some(email) = message.get("email").and_then(Value::as_str) {
                        self.mail_board_invite(db, &actor, field("list_id")?, email, field("role")?)
                            .await?;
                    }
                    Ok(json!({"status":"processed"}))
                }
                "invite_create" => {
                    let person = field("person_id")?;
                    let invite =
                        tasks::create_space_invite(db, &actor, field("space_id")?, person, field("role")?).await?;
                    self.send_users(
                        &self.lock(),
                        &[person.to_string()],
                        &json!({"t":"team_invites_changed"}),
                    );
                    Ok(invite)
                }
                "member_role" => {
                    let (space, person) = (field("space_id")?, field("person_id")?);
                    tasks::change_role(db, &actor, space, person, field("role")?).await?;
                    self.member_put(db, space, person, false).await;
                    Ok(json!({"space_id":space,"person_id":person}))
                }
                "member_remove" => {
                    let (space, person) = (field("space_id")?, field("person_id")?);
                    let changed = tasks::remove_member(db, &actor, space, person).await?;
                    self.member_gone(db, space, person, &changed).await;
                    Ok(json!({"space_id":space,"person_id":person}))
                }
                "invites_list" => Ok(json!(tasks::space_invites(db, &actor).await?)),
                "invite_accept" => {
                    let (space, joined) = tasks::accept_space_invite(db, &actor, field("invite_id")?).await?;
                    if joined {
                        self.member_put(db, &space, &actor.user_id, true).await;
                    }
                    self.send_users(
                        &self.lock(),
                        std::slice::from_ref(&actor.user_id),
                        &json!({"t":"team_invites_changed"}),
                    );
                    Ok(json!({"space_id": space, "joined": joined}))
                }
                "invite_revoke" => {
                    tasks::revoke_space_invite(db, &actor, field("invite_id")?).await?;
                    Ok(json!({}))
                }
                "person_invite_create" if self.is_cloud() => {
                    // People join a cloud hub by signing up; they share through workspace invitations.
                    Err(tasks::Error::Forbidden("people sign up themselves".into()))
                }
                "person_invite_create" => self.person_invite(db, device, &actor, message).await,
                "person_invites_list" => Ok(json!(tasks::person_invites(db, &actor, self.hub_owner(device)).await?)),
                "person_invite_revoke" => {
                    tasks::revoke_person_invite(db, &actor, self.hub_owner(device), field("invite_id")?).await?;
                    Ok(json!({}))
                }
                _ => Err(tasks::invalid("op", "unsupported team operation")),
            }
        }
        .await;
        let reply = match result {
            Ok(result) => json!({"t":"team_result","request_id":request_id,"op":op,"ok":true,"result":result}),
            Err(error) => {
                let code = match error {
                    tasks::Error::NotFound(_) => "not_found",
                    tasks::Error::Scope | tasks::Error::Forbidden(_) => "forbidden",
                    tasks::Error::KeyReused => "invalid",
                    tasks::Error::EmailTaken => "email_taken",
                    tasks::Error::Invalid { field, .. } => match field.as_str() {
                        "mail_unavailable" => "mail_unavailable",
                        "mail_failed" => "mail_failed",
                        "mail_rate_limit" => "mail_rate_limit",
                        _ => "invalid",
                    },
                    _ => "internal",
                };
                json!({"t":"team_result","request_id":request_id,"op":op,"ok":false,"error":code})
            }
        };
        self.send_device(&self.lock(), &device.id, &reply);
    }

    /// `person_invite_create`: an invitation of someone new, `{id, code, link, expires_ms, emailed}`. The code is
    /// kept only as the hash of the proof it makes, and goes only to the asking device (and to the invitee's
    /// e-mail, if given and mail is set up).
    async fn person_invite(
        &self,
        db: &mut Db,
        device: &Device,
        actor: &tasks::Actor,
        message: &Object,
    ) -> tasks::Result<Value> {
        let new = tasks::new_person(db, actor, self.hub_owner(device), message).await?;
        let code = joining::new_code();
        let proof = joining::proof(&code, &self.config.fingerprint);
        let mut made = tasks::add_person_invite(db, actor, &new, &crate::store::digest(&proof)).await?;
        let (shown, link) = (joining::shown(&code), self.join_link(&self.lock(), &device.id, &code));
        let emailed = match &new.email {
            Some(email) if self.mail_available() => {
                let inviter = one_line(&tasks::user_name(db, &actor.user_id).await?.unwrap_or_default());
                let lang = tasks::person_lang(db, &actor.user_id).await?.unwrap_or_default();
                let mail =
                    crate::letter::person_invite(lang, &inviter, &one_line(&self.name(&self.lock())), &shown, &link);
                let sent = self.send_mail(email, &mail.subject, &mail.text);
                if !sent {
                    tracing::warn!("a person invite e-mail could not be queued");
                }
                sent
            }
            _ => false,
        };
        made["code"] = json!(shown);
        made["link"] = json!(link);
        made["emailed"] = json!(emailed);
        Ok(made)
    }

    /// `ondaero://join?v=2&c=<code>&fp=<fp>&a=<hosts>&p=<port>&n=<hub name>`, with the host the inviting device
    /// reaches the hub at.
    /// A cloud hub's: `ondaero://join?v=3&u=<its https address>&c=<code>&n=<name>`.
    pub fn join_link(&self, st: &State, device_id: &str, code: &str) -> String {
        if let Some(cloud) = self.cloud() {
            return format!(
                "ondaero://join?v=3&u={}&c={}&n={}",
                py::quote_plus(&cloud.public_url),
                joining::normal(code),
                py::quote(&self.name(st)),
            );
        }
        let hosts = st.hosts.get(device_id).cloned().unwrap_or_default();
        format!(
            "ondaero://join?v=2&c={}&fp={}&a={}&p={}&n={}",
            joining::normal(code),
            self.config.fingerprint,
            py::quote(&hosts),
            self.config.tls_port,
            py::quote(&self.name(st)),
        )
    }

    /// `{"t":"profile"}`: the device's person changes their own name or e-mail; answered with `profile_result`.
    async fn profile(&self, db: &mut Db, device: &Device, message: &Object) {
        let text = |key: &str| match message.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.as_str())),
            Some(_) => Err(tasks::invalid(key, "a string")),
        };
        let mut pending = false;
        let person = device.user_id.as_str();
        let result = async {
            let (name, email) = (text("name")?, text("email")?);
            if self.is_cloud() {
                let change = self.email_change(db, person, email, text("email_code")?).await?;
                pending = change == EmailChange::Pending;
                return tasks::set_profile(db, person, name, None).await;
            }
            tasks::set_profile(db, person, name, email).await
        }
        .await;
        let changed = result.is_ok();
        let mut reply = match result {
            Ok(me) => json!({"t": "profile_result", "ok": true, "me": me}),
            Err(error) => {
                let code = match error {
                    tasks::Error::EmailTaken => "email_taken",
                    tasks::Error::Invalid { field, .. } if field == "mail_rate_limit" => "mail_rate_limit",
                    tasks::Error::Invalid { .. } => "invalid",
                    tasks::Error::Db(error) => {
                        tracing::error!("database: {error}");
                        "internal"
                    }
                    _ => "internal",
                };
                json!({"t": "profile_result", "ok": false, "error": code})
            }
        };
        if pending {
            reply["pending"] = json!("email");
        }
        if let Some(request_id) = message.get("request_id").and_then(Value::as_str) {
            reply["request_id"] = json!(py::cut(request_id, 128));
        }
        self.send_device(&self.lock(), &device.id, &reply);
        // The answer first, then what every device of the person (this one too) and the spaces hear.
        if changed {
            self.profile_changed(db, person).await;
        }
    }

    /// A cloud account's e-mail changes only with a code mailed to the new address: `email` asks for one (whoever
    /// has the address or not, the answer is the same), `code` (as typed) confirms it. An address someone else has
    /// is refused as `invalid` only once the code is proven, so only the mailbox's owner may learn it. The address
    /// is the account's: it is never removed.
    pub async fn email_change(
        &self,
        db: &mut Db,
        person: &str,
        email: Option<&str>,
        code: Option<&str>,
    ) -> tasks::Result<EmailChange> {
        let key = format!("email:{person}");
        if let Some(code) = code.map(str::trim).filter(|code| !code.is_empty()) {
            let binding = self.binding();
            let proven = self
                .lock()
                .mailed
                .prove(&key, &joining::proof(code, &binding), &binding);
            let Some(joining::Purpose::Email(address)) = proven else {
                return Err(tasks::invalid("email_code", "wrong or expired code"));
            };
            let _turn = self.turn(&format!("email:{person}")).await;
            let mut tx = db.begin().await?;
            let old = tasks::me_wire(&mut tx, person).await?["email"]
                .as_str()
                .map(str::to_string);
            match tasks::set_profile(&mut tx, person, None, Some(&address)).await {
                Ok(_) => {}
                Err(tasks::Error::EmailTaken) => return Err(tasks::invalid("email", "this address cannot be used")),
                Err(error) => return Err(error),
            }
            if let Some(old) = old.filter(|old| *old != address) {
                // No change that the old mailbox does not hear of.
                self.email_changed(&mut tx, person, &old).await?;
            }
            tx.commit().await?;
            return Ok(EmailChange::Changed);
        }
        let Some(email) = email else {
            return Ok(EmailChange::None);
        };
        let address = tasks::clean_email(email).ok_or_else(|| tasks::invalid("email", "not an e-mail address"))?;
        if tasks::me_wire(db, person).await?["email"] == address.as_str() {
            return Ok(EmailChange::None);
        }
        let lang = tasks::person_lang(db, person).await?.unwrap_or_default();
        let mut st = self.lock();
        if !st.email_codes.take(&address) || !st.mailed.mails.take("hub") {
            return Err(tasks::invalid(
                "mail_rate_limit",
                "too many codes asked for, wait an hour",
            ));
        }
        let code = st.mailed.issue(&key, joining::Purpose::Email(address.clone()));
        let mail = crate::letter::email_change(lang, &code);
        if !self.send_mail(&address, &mail.subject, &mail.text) {
            st.mailed.forget(&key);
            tracing::warn!("an e-mail change code could not be queued");
            return Err(tasks::invalid("mail_failed", "the code could not be sent"));
        }
        Ok(EmailChange::Pending)
    }

    /// Tells the mailbox an account's e-mail was changed from, with a link that takes the account back.
    async fn email_changed(&self, db: &mut Db, person: &str, old: &str) -> tasks::Result<()> {
        let secret = crate::random::token_urlsafe(32);
        let mut undos = email_undos(db, person).await?;
        undos.push(json!({"hash": crate::store::digest(&secret), "email": old,
                          "until_ms": now_ms() + joining::EMAIL_UNDO_MS}));
        mesh_put(
            db,
            &Mesh::Person(person.to_string()),
            "email_undo",
            &Value::Array(undos),
        )
        .await?;
        let lang = tasks::person_lang(db, person).await?.unwrap_or_default();
        let link = format!(
            "{}/v1/email-undo?t={person}.{secret}&lang={}",
            self.binding().trim_end_matches('/'),
            lang.code()
        );
        let mail = crate::letter::email_changed(lang, &link);
        if !self.send_mail(old, &mail.subject, &mail.text) {
            tracing::warn!("an e-mail change notice could not be queued");
            return Err(tasks::invalid(
                "mail_failed",
                "the old address could not be told, try again later",
            ));
        }
        Ok(())
    }

    /// The old mailbox takes the account back: its address is the account's again, and whoever was signed in is out
    /// (devices, API tokens, assistants). It then signs in with a code as ever.
    pub async fn email_undo(&self, db: &mut Db, token: &str) -> crate::db::Result<EmailUndo> {
        let Some((person, _)) = email_undo_of(db, token).await? else {
            return Ok(EmailUndo::Unknown);
        };
        let _turn = self.turn(&format!("email:{person}")).await;
        // As it is now that no other change of it is under way.
        let Some((_, email)) = email_undo_of(db, token).await? else {
            return Ok(EmailUndo::Unknown);
        };
        let mut tx = db.begin().await?;
        match tasks::set_profile(&mut tx, &person, None, Some(&email)).await {
            Ok(_) => {}
            Err(tasks::Error::EmailTaken) => return Ok(EmailUndo::Taken),
            Err(error) => return Err(db_error(error)),
        }
        let devices: Vec<String> = tx
            .query_map("SELECT id FROM devices WHERE user_id = ?", [&person], |row| row.get(0))
            .await?;
        for device in &devices {
            tx.remove_device(device).await?;
        }
        tasks::revoke_everything(&mut tx, &person).await?;
        tx.execute(
            "DELETE FROM person_state WHERE person_id = ? AND key IN ('email_undo', 'recovery_ms')",
            [&person],
        )
        .await?;
        tx.commit().await?;
        {
            let mut st = self.lock();
            for device in &devices {
                self.forget_device(&mut st, device, 4001, "removed");
            }
            let mesh = Mesh::Person(person.clone());
            st.joins.retain(|_, pending| pending.mesh != mesh);
            st.invites
                .retain(|_, invite| !matches!(&invite.grant, Grant::Asked(by) if devices.contains(by)));
            st.mailed.forget(&format!("email:{person}"));
            st.mailed.forget(&format!("delete:{person}"));
        }
        for device in &devices {
            self.transfers_released(db, device).await;
        }
        self.profile_changed(db, &person).await;
        tracing::info!("an account was taken back by its earlier e-mail");
        Ok(EmailUndo::Done)
    }

    /// A person's name or e-mail changed: their devices get `me`, and the spaces they are in a `member` put.
    pub async fn profile_changed(&self, db: &mut Db, person: &str) {
        let mut me = logged(tasks::me_wire(db, person).await.map_err(db_error));
        if !me.is_object() {
            return;
        }
        me["t"] = json!("me");
        self.send_users(&self.lock(), &[person.to_string()], &me);
        for (space, _, _) in logged(tasks::spaces(db, person).await.map_err(db_error)) {
            if let Some(member) = logged(tasks::member_wire(db, &space, person).await.map_err(db_error)) {
                self.send_space(db, &space, &json!({"t": "member", "op": "put", "member": member}))
                    .await;
            }
        }
    }

    /// A device came in at once with a person's code (`via`: `email` or `invite`): every owner device is told.
    pub async fn signed_in(&self, db: &mut Db, device: &Device, via: &str) {
        let name = logged(tasks::user_name(db, &device.user_id).await.map_err(db_error));
        let told = json!({"t": "device_signed_in", "device": device.public(false), "person_id": device.user_id,
                          "person_name": name, "via": via});
        if self.is_cloud() {
            let mesh = self.mesh_of(device);
            // Every other device of the account, and its mailbox.
            self.send(&self.lock(), &mesh, &told, "others", Some(&device.id), None);
            self.mail_signed_in(db, device).await;
            return;
        }
        self.to_owners(&self.lock(), &Mesh::Hub, &told);
    }

    /// A cloud account's mailbox hears of each new sign-in (nothing of the device but its kind and system).
    pub async fn mail_signed_in(&self, db: &mut Db, device: &Device) {
        let email = logged(tasks::me_wire(db, &device.user_id).await.map_err(db_error))["email"]
            .as_str()
            .map(str::to_string);
        let Some(email) = email else { return };
        let platform = one_line(&device.platform);
        let what = if platform.is_empty() {
            device.kind.clone()
        } else {
            format!("{}, {platform}", device.kind)
        };
        let lang = logged(tasks::person_lang(db, &device.user_id).await.map_err(db_error)).unwrap_or_default();
        let mail = crate::letter::signed_in(lang, &what);
        if !self.send_mail(&email, &mail.subject, &mail.text) {
            tracing::warn!("a sign-in notice could not be queued");
        }
    }

    /// What a code's proof is bound to: the certificate's fingerprint the device sees, or on a cloud hub the
    /// address the apps reach it at (a phishing hub relaying a code gets a proof for its own address).
    pub fn binding(&self) -> String {
        match self.cloud() {
            Some(cloud) => cloud.public_url.clone(),
            None => self.config.fingerprint.clone(),
        }
    }

    /// How many devices a person has.
    pub fn devices_of(&self, st: &State, person: &str) -> usize {
        st.devices.count(person)
    }

    fn command(self: &Arc<Self>, st: &mut State, device: &Device, message: &Object) -> Option<(String, usize)> {
        let name = py::text_of(message, "name", "");
        let args = match message.get("args") {
            Some(args) if py::truthy(args) => args.clone(),
            _ => json!({}),
        };
        let to = py::text_of(message, "to", "others");
        // Each command has its own id: a device runs one id once, however often it is delivered.
        let command = json!({
            "t": "command",
            "id": crate::random::token_hex(8),
            "ms": now_ms(),
            "from": device.id,
            "name": name,
            "args": args,
        });
        let mesh = self.mesh_of(device);
        let mut sent = self.send(st, &mesh, &command, &to, Some(&device.id), Some(&name));
        if mesh == self.legacy_mesh(st)
            && (name == "reject" || name == "find")
            && ["phones", "others", "all"].contains(&to.as_str())
        {
            let (count, ask_phone) = self.legacy_phone_ask(st, &name);
            sent += count;
            if ask_phone {
                return Some((name, sent));
            }
        }
        if name == "reject" {
            self.call_ended(st, &mesh);
        }
        tracing::info!("{} asks {name} of {to} ({sent})", device.name);
        None
    }

    /// A note, a call or the battery: to the other devices, and to the first hub's listeners.
    fn event(&self, st: &mut State, device: &Device, kind: &str, data: &Object) {
        let values: IndexMap<String, String> = data
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| (key.clone(), py::text(value)))
            .collect();
        if kind == "battery" {
            let Some(level) = values.get("level").and_then(|level| py::parse_int(level)) else {
                return;
            };
            let charging = values
                .get("charging")
                .is_some_and(|value| ["1", "true", "True"].contains(&value.as_str()));
            self.battery(st, &device.id, level.clamp(0, 100), charging);
            return;
        }
        if !FORWARDED.contains(&kind) {
            return;
        }
        let told = json!({"t": "event", "from": device.id, "kind": kind, "data": data});
        self.send(st, &self.mesh_of(device), &told, "others", Some(&device.id), None);
        if kind == "mixer" || self.mesh_of(device) != self.legacy_mesh(st) {
            return;
        }
        let line = format!("/{kind}?{}", py::urlencode(&values));
        if kind == "call" {
            let ring = call_state(values.get("state").map_or("", String::as_str)) == "ring";
            st.ringing = ring.then(|| (line.clone(), Instant::now()));
        }
        self.legacy_send(st, &line, None);
    }

    /// A device's battery, as it says. One that is as it was is not news: nobody is told and nothing is written.
    fn battery(&self, st: &mut State, device_id: &str, level: i64, charging: bool) {
        let Some(kept) = st.devices.get_mut(device_id) else {
            return;
        };
        let before = kept.battery;
        if (before, kept.charging) == (Some(level), charging) {
            return;
        }
        (kept.battery, kept.charging) = (Some(level), charging);
        let kept = kept.clone();
        st.unsaved.insert(kept.id.clone());
        self.battery_news(st, &kept, before, level, charging);
        self.device_changed(st, &kept.id);
        if self.mesh_of(&kept) != self.legacy_mesh(st) {
            return;
        }
        if kept.kind == "phone" {
            let line = format!("/battery?{}", py::urlencode([("level", level.to_string())]));
            self.legacy_send(st, &line, Some("battery"));
        } else {
            let line = format!(
                "/device?{}",
                py::urlencode([
                    ("id", kept.id.clone()),
                    ("name", kept.name.clone()),
                    ("level", level.to_string()),
                    ("charging", i64::from(charging).to_string()),
                ])
            );
            self.legacy_send(st, &line, Some(&format!("device:{}", kept.id)));
        }
    }

    pub fn call_ended(&self, st: &mut State, mesh: &Mesh) {
        if *mesh == self.legacy_mesh(st) {
            st.ringing = None;
            self.legacy_send(st, "/call?state=end", None);
        }
        let ended = json!({"t": "event", "from": "hub", "kind": "call", "data": {"state": "end"}});
        self.send(st, mesh, &ended, "all", None, None);
    }

    async fn task(self: &Arc<Self>, db: &mut Db, device: &Device, message: &Object) -> crate::db::Result<()> {
        let clock = tasks::clock_of(db, &self.config.clock, &device.user_id)
            .await
            .map_err(db_error)?;
        if message.get("op").and_then(Value::as_str) == Some("delete") {
            let task_id = py::text_of(message, "id", "");
            let updated = py::int_or(message, "updated_ms", now_ms());
            let deleted = tasks::device_delete(db, &device.user_id, &task_id, updated).await;
            if let Some(space) = deleted.map_err(db_error)? {
                self.task_deleted(db, &space, &task_id, updated).await;
            }
            return Ok(());
        }
        let put = match message.get("task") {
            Some(Value::Object(task)) => task.clone(),
            Some(task) if py::truthy(task) => return Ok(()),
            _ => Object::new(),
        };
        let kept = tasks::device_put(db, &device.user_id, &clock, &put).await;
        if let Some(changed) = kept.map_err(db_error)? {
            self.task_changed(db, &changed).await;
        }
        Ok(())
    }

    // Tasks changed through the API, MCP or a device

    /// Tells the devices of the task's space (and of the space it left) and moves the reminders.
    /// A task deleted (on a device or over the API): told to everyone who saw it.
    pub async fn task_deleted(self: &Arc<Self>, db: &mut Db, space: &str, id: &str, updated: i64) {
        let _turn = self.turn(&format!("task:{id}")).await;
        let told = json!({"t": "task", "op": "delete", "id": id, "updated_ms": updated});
        self.send_space(db, space, &told).await;
        self.reminders_changed();
    }

    pub async fn task_changed(self: &Arc<Self>, db: &mut Db, changed: &tasks::Changed) {
        if let Some(linked) = &changed.companion {
            self.announce_task(db, linked).await;
        }
        self.announce_task(db, changed).await;
    }

    async fn announce_task(self: &Arc<Self>, db: &mut Db, changed: &tasks::Changed) {
        let task = &changed.task;
        let _turn = self.turn(&format!("task:{}", task.id)).await;
        // Another change of it may have been kept and told since this one was: the last thing told is how it is now.
        let now = self.told(tasks::newer(db, task).await.map_err(db_error));
        match &now {
            Some((_, true)) => return,
            Some((newer, false)) => {
                let told = json!({"t": "task", "op": "put", "task": newer.wire()});
                self.send_space(db, &newer.space_id, &told).await;
            }
            None => {
                let told = json!({"t": "task", "op": "put", "task": task.wire()});
                self.send_space(db, &task.space_id, &told).await;
            }
        }
        let gone = json!({"t": "task", "op": "delete", "id": task.id, "updated_ms": task.updated_ms});
        if let Some(left) = changed.left_space.as_deref() {
            let staying = self.told(tasks::members(db, &task.space_id).await.map_err(db_error));
            let mut users = self.told(tasks::members(db, left).await.map_err(db_error));
            users.retain(|user| !staying.contains(user));
            self.send_users(&self.lock(), &users, &gone);
        }
        if let Some(old) = &changed.left_list {
            let board = format!("board:{}", task.list_id);
            let current = self.told(tasks::members(db, &board).await.map_err(db_error));
            let mut lost = self.told(tasks::guests(db, old).await.map_err(db_error));
            lost.retain(|person| !current.contains(person));
            self.send_users(&self.lock(), &lost, &gone);
        }
        if !changed.assigned.is_empty() {
            let by = self.told(tasks::user_name(db, &changed.by).await.map_err(db_error));
            let data = json!({"app": "Ondaero", "title": "Assigned to you", "text": task.title, "code": "assigned",
                              "args": {"title": task.title, "task_id": task.id, "by": by.unwrap_or_default()}});
            let told = json!({"t": "event", "from": "hub", "kind": "note", "data": data});
            self.send_users(&self.lock(), &changed.assigned, &told);
        }
        self.reminders_changed();
    }

    /// A person was put in a space or given another role there. Everyone there hears of it; someone new to it also
    /// gets the space, its people, lists and tasks.
    pub async fn member_put(&self, db: &mut Db, space: &str, person: &str, new: bool) {
        let Some(member) = logged(tasks::member_wire(db, space, person).await.map_err(db_error)) else {
            return;
        };
        self.send_space(db, space, &json!({"t": "member", "op": "put", "member": member}))
            .await;
        if !new {
            return;
        }
        let people = [person.to_string()];
        let team = logged(
            tasks::team_of(db, &tasks::Actor::person(person, true, ""))
                .await
                .map_err(db_error),
        );
        if let Some(info) = team["spaces"]
            .as_array()
            .and_then(|spaces| spaces.iter().find(|info| info["id"] == space))
        {
            self.send_users(
                &self.lock(),
                &people,
                &json!({"t": "space", "op": "put", "space": info}),
            );
        }
        for other in logged(tasks::members(db, space).await.map_err(db_error)) {
            if let Some(member) = logged(tasks::member_wire(db, space, &other).await.map_err(db_error)) {
                self.send_users(
                    &self.lock(),
                    &people,
                    &json!({"t": "member", "op": "put", "member": member}),
                );
            }
        }
        for list in logged(tasks::lists_of(db, person).await.map_err(db_error)) {
            if list.space_id == space {
                self.send_users(
                    &self.lock(),
                    &people,
                    &json!({"t": "list", "op": "put", "list": list.wire()}),
                );
            }
        }
        for task in logged(tasks::tasks_of(db, person).await.map_err(db_error)) {
            if task.space_id == space {
                self.send_users(
                    &self.lock(),
                    &people,
                    &json!({"t": "task", "op": "put", "task": task.wire()}),
                );
            }
        }
    }

    /// A person left a space: they and everyone there hear of it, and the tasks they were assigned to are sent again.
    pub async fn member_removed(self: &Arc<Self>, db: &mut Db, space: &str, person: &str, changed: &[tasks::Task]) {
        self.member_gone(db, space, person, changed).await;
        self.reminders_changed();
    }

    /// `member_removed` but for the reminders (the caller moves them).
    async fn member_gone(&self, db: &mut Db, space: &str, person: &str, changed: &[tasks::Task]) {
        let gone = json!({"t": "member", "op": "delete", "space_id": space, "person_id": person});
        self.send_space(db, space, &gone).await;
        self.send_users(&self.lock(), &[person.to_string()], &gone);
        for task in changed {
            // The task's own space: `space` may be a board of it (`board:<list>`).
            let told = json!({"t": "task", "op": "put", "task": task.wire()});
            self.send_space(db, &task.space_id, &told).await;
        }
        self.transfers_check(db).await;
    }

    /// A list (and its tasks) deleted: the space's devices hear of each task and then the list, the reminders move,
    /// and the files of its tasks' attachments are removed.
    pub async fn list_deleted(self: &Arc<Self>, db: &mut Db, gone: &tasks::DeletedList) {
        let members = logged(tasks::members(db, &gone.space_id).await.map_err(db_error));
        self.notify_removed_list(&self.lock(), gone, &members);
        self.transfers_check(db).await;
        self.reminders_changed();
        self.remove_files(gone.attachments.clone());
    }

    fn notify_removed_list(&self, st: &State, gone: &tasks::DeletedList, members: &[String]) {
        for (task, updated) in &gone.tasks {
            let told = json!({"t":"task","op":"delete","id":task,"updated_ms":updated});
            self.send_users(st, members, &told);
            self.send_users(st, &gone.board_guests, &told);
        }
        let told = json!({"t":"list","op":"delete","id":gone.id,"updated_ms":gone.updated_ms});
        self.send_users(st, members, &told);
        self.send_users(st, &gone.board_guests, &told);
        for person in &gone.board_guests {
            self.send_users(
                st,
                std::slice::from_ref(person),
                &json!({"t":"member","op":"delete","space_id":format!("board:{}",gone.id),"person_id":person}),
            );
        }
    }

    fn remove_files(self: &Arc<Self>, ids: Vec<String>) {
        if ids.is_empty() || self.storage.is_none() {
            return;
        }
        let hub = self.clone();
        tokio::spawn(async move {
            let Some(storage) = &hub.storage else { return };
            for id in ids {
                if let Err(error) = storage.remove(Kind::Attachment, &id).await {
                    // Its row stays: it is tried again as the hub starts.
                    tracing::warn!("a file stays a little longer: {error}");
                    continue;
                }
                if let Ok(mut db) = hub.db().await {
                    logged(db.execute("DELETE FROM pending_file_removal WHERE id=?", [id]).await);
                }
            }
        });
    }

    /// A list deletion from a device. It always hears back with `list_result`. A delete that did not
    /// take (refused, or older than the list's last change) while the list is still there sends the device the
    /// list and its tasks again, so a device that deleted them at once gets them back.
    async fn device_list_delete(self: &Arc<Self>, db: &mut Db, device: &Device, message: &Object) {
        let id = py::cut(&py::text_of(message, "id", ""), 64);
        let updated = py::int_or(message, "updated_ms", now_ms());
        let result = tasks::delete_list(db, &tasks::device_actor(&device.user_id), &id, updated).await;
        let error = match result {
            Ok(Some(gone)) => {
                self.list_deleted(db, &gone).await;
                None
            }
            Ok(None) => {
                self.list_restored(db, device, &id).await;
                None
            }
            Err(error) => {
                self.list_restored(db, device, &id).await;
                Some(match error {
                    tasks::Error::DefaultList => "default_list",
                    tasks::Error::Scope | tasks::Error::Forbidden(_) => "forbidden",
                    tasks::Error::NotFound(_) => "not_found",
                    tasks::Error::Invalid { .. } => "invalid",
                    tasks::Error::Db(error) => {
                        tracing::error!("database: {error}");
                        "internal"
                    }
                    _ => "internal",
                })
            }
        };
        let mut reply = json!({"t": "list_result", "op": "delete", "id": id, "ok": error.is_none()});
        if let Some(error) = error {
            reply["error"] = json!(error);
        }
        if let Some(request_id) = message.get("request_id").and_then(Value::as_str) {
            reply["request_id"] = json!(py::cut(request_id, 128));
        }
        self.send_device(&self.lock(), &device.id, &reply);
    }

    /// The list `id` and its tasks, to one device, if its person still sees the list.
    async fn list_restored(&self, db: &mut Db, device: &Device, id: &str) {
        let lists = logged(tasks::lists_of(db, &device.user_id).await.map_err(db_error));
        let Some(list) = lists.iter().find(|list| list.id == id) else {
            return;
        };
        self.send_device(
            &self.lock(),
            &device.id,
            &json!({"t": "list", "op": "put", "list": list.wire()}),
        );
        for task in logged(tasks::tasks_of(db, &device.user_id).await.map_err(db_error)) {
            if task.list_id == id {
                self.send_device(
                    &self.lock(),
                    &device.id,
                    &json!({"t": "task", "op": "put", "task": task.wire()}),
                );
            }
        }
    }

    /// A list changed: first the tasks its change of columns moved (each a `task` put), then the list.
    pub async fn list_put(&self, db: &mut Db, changed: &tasks::ListChanged) {
        for task in &changed.moved {
            self.send_space(
                db,
                &task.space_id,
                &json!({"t": "task", "op": "put", "task": task.wire()}),
            )
            .await;
        }
        self.list_changed(db, &changed.list).await;
    }

    pub async fn list_changed(&self, db: &mut Db, list: &tasks::List) {
        self.send_space(
            db,
            &list.space_id,
            &json!({"t": "list", "op": "put", "list": list.wire()}),
        )
        .await;
    }

    /// A comment put or deleted on a device: everyone in the task's space hears of it.
    async fn comment(&self, db: &mut Db, device: &Device, message: &Object) -> crate::db::Result<()> {
        if message.get("op").and_then(Value::as_str) == Some("delete") {
            let id = py::text_of(message, "id", "");
            let deleted = tasks::comment_delete(db, &device.user_id, &id).await;
            if let Some((task_id, space)) = deleted.map_err(db_error)? {
                let told = json!({"t": "comment", "op": "delete", "id": id, "task_id": task_id});
                self.send_space(db, &space, &told).await;
            }
            return Ok(());
        }
        let Some(Value::Object(put)) = message.get("comment") else {
            return Ok(());
        };
        let kept = tasks::comment_put(db, &device.user_id, put).await;
        if let Some((comment, space)) = kept.map_err(db_error)? {
            let told = json!({"t": "comment", "op": "put", "comment": comment});
            self.send_space(db, &space, &told).await;
        }
        Ok(())
    }

    /// `message` to every socket of one device.
    pub fn send_device(&self, st: &State, device_id: &str, message: &Value) {
        let data = text(message);
        for peer in st.sockets.get(device_id).into_iter().flat_map(|peers| peers.values()) {
            peer.send(data.clone());
        }
    }

    /// `message` to the devices of the people in `space`: how many sockets it went to.
    pub async fn send_space(&self, db: &mut Db, space: &str, message: &Value) -> usize {
        let users = logged(tasks::members(db, space).await.map_err(db_error));
        let sent = self.send_users(&self.lock(), &users, message);
        let Some(list) = logged(tasks::board_for_event(db, message).await.map_err(db_error)) else {
            return sent;
        };
        let guests = logged(tasks::guests(db, &list).await.map_err(db_error));
        if guests.is_empty() {
            return sent;
        }
        let mut scoped = message.clone();
        for field in ["task", "list"] {
            if scoped[field].is_object() {
                scoped[field]["space_id"] = json!(format!("board:{list}"))
            }
        }
        sent + self.send_users(&self.lock(), &guests, &scoped)
    }

    pub fn send_users(&self, st: &State, users: &[String], message: &Value) -> usize {
        let data = text(message);
        let mut count = 0;
        for (at, user) in users.iter().enumerate() {
            // A person named twice hears once.
            if users[..at].contains(user) {
                continue;
            }
            for device in st.devices.of(user) {
                let peers = st.sockets.get(&device.id).into_iter().flat_map(|peers| peers.values());
                count += peers.filter(|peer| peer.send(data.clone())).count();
            }
        }
        count
    }

    /// `/reject` or `/find` to Isle Phone's first version (`/phone`): how many heard it, and whether the first
    /// hub's phone (MacroDroid) is still to be asked to reject the call.
    pub fn legacy_phone_ask(&self, st: &mut State, name: &str) -> (usize, bool) {
        let count = st
            .legacy_phones
            .iter()
            .filter(|listener| listener.queue.try_send(Some(format!("/{name}"))).is_ok())
            .count();
        (count, count == 0 && name == "reject" && self.config.phone_url.is_some())
    }

    /// Asks the first hub's phone (MacroDroid) to reject a call: whether it answered 2xx.
    pub async fn tell_phone(&self) -> bool {
        let Some(url) = &self.config.phone_url else {
            return false;
        };
        let token = self.config.setup_token.as_deref().unwrap_or("None");
        tell_phone(url, token).await
    }

    // Joining

    /// `coming` signed in as `person`'s (none: the hub's first person): `Db::sign_in_device`, one at a time for a person.
    async fn let_in(
        &self,
        db: &mut Db,
        coming: &crate::joining::Coming,
        person: Option<&str>,
    ) -> crate::db::Result<(Device, String)> {
        let mut tx = db.begin().await?;
        let person = match person {
            Some(person) => person.to_string(),
            None => tx.first_user().await?,
        };
        tasks::lock_person(&mut tx, &person).await?;
        let (device, token, again) = tx.sign_in_device(coming, &person).await?;
        tx.commit().await?;
        self.device_in(db, &device, again).await;
        Ok((device, token))
    }

    /// A device that signed in, in memory. If it was there before (`again`), what still speaks with its old token is
    /// gone. Not 4001: the app would take it for its new sign-in being removed.
    pub async fn device_in(&self, db: &mut Db, device: &Device, again: bool) {
        {
            let mut st = self.lock();
            if again {
                self.forget_device(&mut st, &device.id, 4009, "signed_in_again");
            }
            st.devices.insert(device.clone());
        }
        if again {
            self.transfers_released(db, &device.id).await;
        }
    }

    /// The device asking to join comes in: a device of its own, and its token kept for it to fetch once.
    /// Lets the asking device in, as `person`'s (none: the hub's first person).
    /// The device let in, if it was let in by this call. (The answer that waits for it may have been taken by then.)
    pub async fn admit(&self, db: &mut Db, join_id: &str, person: Option<&str>) -> crate::db::Result<Option<Device>> {
        // Taken out of what waits first, so two devices that say yes at once let it in once.
        let pending = {
            let mut st = self.lock();
            let Some(pending) = st.joins.get_mut(join_id) else {
                return Ok(None);
            };
            if pending.device.is_some() || std::mem::replace(&mut pending.admitting, true) {
                return Ok(None);
            }
            crate::joining::Coming {
                name: pending.name.clone(),
                kind: pending.kind.clone(),
                role: pending.role.clone(),
                platform: pending.platform.clone(),
                app_version: pending.app_version.clone(),
                install: pending.install.clone(),
            }
        };
        let added = self.let_in(db, &pending, person).await;
        {
            let mut st = self.lock();
            if let Some(pending) = st.joins.get_mut(join_id) {
                pending.admitting = false;
                if let Ok((device, token)) = &added {
                    pending.device = Some(device.clone());
                    pending.token = Some(token.clone());
                    pending.status = Status::Approved;
                    pending.changed.send_replace(true);
                }
            }
        }
        let (device, _) = added?;
        self.first_invite(db).await;
        Ok(Some(device))
    }

    /// A request to join, as owners get it: with the people on the hub, one of whom the device will be.
    pub async fn join_request(&self, db: &mut Db, mut request: Value, mesh: &Mesh) -> Value {
        request["people"] = match mesh {
            // A cloud account's device: it can only be that account's.
            Mesh::Person(person) => {
                let name = logged(tasks::user_name(db, person).await.map_err(db_error));
                json!([{"id": person, "name": name}])
            }
            Mesh::Hub => json!(logged(tasks::people(db).await.map_err(db_error))),
        };
        request
    }

    /// A device taken away (its token stops working at once): its sockets close with `code`, and its mesh hears of
    /// it. Whether it was there.
    pub async fn remove_device(
        &self,
        db: &mut Db,
        device_id: &str,
        code: u16,
        reason: &'static str,
    ) -> crate::db::Result<bool> {
        let mesh = self.mesh_of_id(&self.lock(), device_id);
        if !db.remove_device(device_id).await? {
            return Ok(false);
        }
        self.forget_device(&mut self.lock(), device_id, code, reason);
        self.transfers_released(db, device_id).await;
        let told = json!({"t": "device_removed", "id": device_id});
        self.send(&self.lock(), &mesh, &told, "all", None, None);
        Ok(true)
    }

    /// A device that is no more: out of memory, and its sockets closed.
    fn forget_device(&self, st: &mut State, device_id: &str, code: u16, reason: &'static str) {
        st.devices.remove(device_id);
        st.media.shift_remove(device_id);
        st.hosts.remove(device_id);
        st.unsaved.remove(device_id);
        for peer in st.sockets.remove(device_id).unwrap_or_default().values() {
            peer.send(Outgoing::Close(code, reason));
        }
    }

    /// Deletes a cloud account (`tasks::delete_account`): its devices' sockets close (4003 `account_deleted`), the
    /// spaces it shared hear that it left (and who owns them now), and its files and those of spaces gone with it
    /// are removed. Whether there was such a person.
    pub async fn delete_account(self: &Arc<Self>, db: &mut Db, person: &str) -> crate::db::Result<bool> {
        self.transfers_of_end(db, person).await;
        let sent: Vec<String> = db
            .query_map("SELECT id FROM sent_files WHERE owner = ?", [person], |row| row.get(0))
            .await?;
        let Some(gone) = tasks::delete_account(db, person).await.map_err(db_error)? else {
            return Ok(false);
        };
        {
            let mut st = self.lock();
            for device in &gone.devices {
                self.forget_device(&mut st, device, 4003, "account_deleted");
            }
            if let Some(state) = st.meshes.remove(&Mesh::Person(person.to_string()))
                && let Some(task) = state.timer_task
            {
                task.abort();
            }
            st.disabled.remove(person);
            st.mailed.forget(&format!("email:{person}"));
            st.mailed.forget(&format!("delete:{person}"));
        }
        for (space, owner, changed) in &gone.shared {
            self.member_removed(db, space, person, changed).await;
            if let Some(owner) = owner
                && let Ok(Some(member)) = tasks::member_wire(db, space, owner).await
            {
                let told = json!({"t": "member", "op": "put", "member": member});
                self.send_space(db, space, &told).await;
            }
        }
        self.reminders_changed();
        self.remove_files(gone.attachments);
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            for id in sent {
                if let Some(storage) = &hub.storage
                    && let Err(error) = storage.remove(Kind::Sent, &id).await
                {
                    tracing::warn!("a deleted account's file is left for the cleaning: {error}");
                }
            }
        });
        Ok(true)
    }

    /// The operator blocks a cloud account (or lets it back): its devices' sockets close (4003 `disabled`), and
    /// its devices and tokens do not work while it is blocked. Whether there is such a person.
    pub async fn set_disabled(&self, db: &mut Db, person: &str, disabled: bool) -> crate::db::Result<bool> {
        let at = disabled.then(now_ms);
        let changed = db
            .execute(
                "UPDATE users SET disabled_ms = ? WHERE id = ?",
                crate::params![at, person],
            )
            .await?;
        if changed == 0 {
            return Ok(false);
        }
        if !disabled {
            self.lock().disabled.remove(person);
            return Ok(true);
        }
        {
            let mut st = self.lock();
            st.disabled.insert(person.to_string());
            let devices: Vec<String> = st.devices.of(person).map(|device| device.id.clone()).collect();
            for device in devices {
                for peer in st.sockets.remove(&device).unwrap_or_default().values() {
                    peer.send(Outgoing::Close(4003, "disabled"));
                }
            }
        }
        self.transfers_of_end(db, person).await;
        Ok(true)
    }

    /// Open sockets closed and first-hub listeners ended, so a restart takes a moment.
    pub async fn shutdown(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        self.close_all(1001, "restart");
        {
            let st = self.lock();
            for listener in st.legacy.iter().chain(&st.legacy_phones) {
                let _ = listener.queue.try_send(None);
            }
        }
        match self.db().await {
            Ok(mut db) => logged(self.save_devices(&mut db).await),
            Err(error) => tracing::warn!("the devices' last battery was not kept: {error}"),
        }
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    /// `GET /health`: who is on, as text.
    pub fn health(&self) -> String {
        let st = self.lock();
        let joined = |mut names: Vec<String>, empty: &str| {
            names.sort();
            if names.is_empty() {
                empty.to_string()
            } else {
                names.join(", ")
            }
        };
        let online = joined(
            st.sockets
                .keys()
                .filter_map(|id| st.devices.get(id))
                .map(|device| device.name.clone())
                .collect(),
            "nobody",
        );
        let first = joined(
            st.legacy.iter().map(|listener| listener.name.clone()).collect(),
            "nobody",
        );
        let phones = joined(
            st.legacy_phones.iter().map(|listener| listener.name.clone()).collect(),
            "none",
        );
        format!(
            "online: {online}\nlistening: {first}\nphone app: {phones}\nsent: {}\n",
            st.sent
        )
    }
}

/// Text for a mail's subject or a line of it: control characters (a line break, say) become spaces.
pub fn one_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Whether a device of `device_mesh` is one of those `to` names, sent in `mesh` (by `sender`): never one of another
/// mesh.
fn addressed(mesh: &Mesh, device_mesh: &Mesh, device: &Device, to: &str, sender: Option<&str>) -> bool {
    if mesh != device_mesh {
        return false;
    }
    let other = Some(device.id.as_str()) != sender;
    match to {
        "all" => true,
        "others" => other,
        "computers" => COMPUTERS.contains(&device.kind.as_str()) && other,
        "phones" => device.kind == "phone" && other,
        _ => device.id == to,
    }
}

/// What a phone's call state means, in any of the words phones use for it.
pub fn call_state(state: &str) -> &'static str {
    let state = state.to_lowercase();
    if ["пропущ", "missed", "пропущений"]
        .iter()
        .any(|word| state.contains(word))
    {
        "missed"
    } else if ["ring", "incoming", "входящ", "вхідн"]
        .iter()
        .any(|word| state.contains(word))
    {
        "ring"
    } else {
        "end"
    }
}

async fn sleep_until_ms(at: i64) {
    loop {
        let left = at - now_ms();
        if left <= 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(left as u64)).await;
    }
}

/// `GET <url>?…&token=<token>` over plain HTTP: whether the phone answered 2xx.
async fn tell_phone(url: &str, token: &str) -> bool {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let Ok(target) = url::Url::parse(url) else {
        tracing::warn!("phone not reached: its address cannot be read");
        return false;
    };
    let host = target.host_str().unwrap_or_default().to_string();
    let port = target.port().unwrap_or(80);
    let query: Vec<String> = [
        target.query().unwrap_or_default().to_string(),
        py::urlencode([("token", token)]),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect();
    let request = format!(
        "GET {}?{} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n",
        target.path(),
        query.join("&")
    );
    let wait = Duration::from_secs(6);
    let status = async {
        let mut stream = tokio::time::timeout(wait, tokio::net::TcpStream::connect((host.as_str(), port))).await??;
        stream.write_all(request.as_bytes()).await?;
        let mut line = String::new();
        tokio::time::timeout(wait, BufReader::new(stream).read_line(&mut line)).await??;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(line)
    }
    .await;
    match status {
        Ok(line) => line.split(' ').nth(1).is_some_and(|code| code.starts_with('2')),
        Err(error) => {
            tracing::warn!("phone not reached: {error}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Mesh, addressed};
    use crate::store::Device;

    fn device(id: &str, kind: &str, person: &str) -> Device {
        Device {
            id: id.into(),
            name: id.into(),
            kind: kind.into(),
            battery: None,
            charging: false,
            last_seen_ms: 0,
            role: "owner".into(),
            platform: String::new(),
            app_version: String::new(),
            user_id: person.into(),
            accepts: None,
        }
    }

    #[test]
    fn addressed_never_reaches_another_mesh() {
        let (a, b) = (Mesh::Person("a".into()), Mesh::Person("b".into()));
        let phone = device("b-phone", "phone", "b");
        for to in ["all", "others", "phones", "computers", "b-phone"] {
            assert!(!addressed(&a, &b, &phone, to, Some("a-pc")), "{to}");
            assert!(!addressed(&Mesh::Hub, &b, &phone, to, None), "{to}");
            assert!(addressed(&b, &b, &phone, to, Some("b-pc")) || to == "computers", "{to}");
        }
        let pc = device("pc", "windows", "a");
        assert!(addressed(&a, &a, &pc, "computers", Some("phone")));
        assert!(!addressed(&a, &a, &pc, "others", Some("pc")));
        assert!(!addressed(&a, &a, &pc, "phones", None));
        assert!(addressed(&a, &a, &pc, "pc", None));
    }
}

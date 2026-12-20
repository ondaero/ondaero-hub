// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub itself: the devices, their connections, and what they share (docs/protocol.md).
//!
//! Everything a request or a socket changes goes through one lock, held only for plain work (memory and the
//! database), never across waiting: messages to a socket are queued to that socket's own writer. What waits (the
//! timer, reminders, asking the first hub's phone) runs in its own task. The HTTP side (`http`) only reads requests
//! and calls in here, so a dashboard can call the same methods.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::joining::{Grant, Invite, Join, Status, Tries, Window};
use crate::pomodoro::{Phase, Pomodoro, Transition};
use crate::py::{self, Object};
use crate::store::{Device, Store, now_ms};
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
fn email_undos(store: &Store, person: &str) -> rusqlite::Result<Vec<Value>> {
    let kept = mesh_get(store, &Mesh::Person(person.to_string()), "email_undo")?;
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
pub fn email_undo_of(store: &Store, token: &str) -> rusqlite::Result<Option<(String, String)>> {
    let Some((person, secret)) = token.split_once('.') else {
        return Ok(None);
    };
    let hash = crate::store::digest(secret);
    Ok(email_undos(store, person)?
        .iter()
        .find(|undo| undo["hash"] == hash.as_str())
        .and_then(|undo| Some((person.to_string(), undo["email"].as_str()?.to_string()))))
}

/// Where the code that deletes an account goes: its e-mail, but the first address that may still take it back if there
/// is one, so whoever changed the e-mail cannot also delete the account.
pub fn deletion_address(store: &Store, person: &str) -> rusqlite::Result<Option<String>> {
    if let Some(undo) = email_undos(store, person)?.first() {
        return Ok(undo["email"].as_str().map(str::to_string));
    }
    let me = tasks::me_wire(store.connection(), person).map_err(db_error)?;
    Ok(me["email"].as_str().map(str::to_string))
}

/// What a device may tell the others (the battery is the hub's own business).
pub const FORWARDED: [&str; 3] = ["note", "call", "mixer"];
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
    /// The old shared token of protocol 1, while devices still move over.
    pub setup_token: Option<String>,
    /// The first hub's phone (MacroDroid), asked to reject a call when no phone app listens.
    pub phone_url: Option<String>,
    /// The hub's time zone: due times and "today" are in it.
    pub clock: tasks::Clock,
    /// Cloud mode (`None`: self-hosted): its address, sign-up and limits.
    pub cloud: Option<crate::config::Cloud>,
}

/// What a socket's writer is told to do.
#[derive(Debug)]
pub enum Outgoing {
    Text(String),
    Close(u16, &'static str),
}

pub type Peer = mpsc::UnboundedSender<Outgoing>;

/// Hands an e-mail (to, subject, text) to a private, non-blocking delivery queue: whether it was taken (not that it
/// was delivered). The text may hold a code: never log it.
pub type MailSink = dyn Fn(&str, &str, &str) -> bool + Send + Sync;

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
pub struct MeshState {
    pub settings: Object,
    pub focus_log: Vec<Value>,
    pub timer: Pomodoro,
    timer_task: Option<AbortHandle>,
}

impl MeshState {
    /// As kept: in `person_state` (a self-hosted hub's from before meshes were people's: the kv table).
    fn load(store: &Store, mesh: &Mesh) -> MeshState {
        let get = |key: &str| logged(mesh_get(store, mesh, key));
        let mut settings = default_settings();
        settings.extend(object(get("settings")));
        let focus_log = match get("focus_log") {
            Value::Array(entries) => entries,
            _ => Vec::new(),
        };
        MeshState {
            settings,
            focus_log,
            timer: Pomodoro::load(&object(get("timer"))),
            timer_task: None,
        }
    }
}

fn mesh_get(store: &Store, mesh: &Mesh, key: &str) -> rusqlite::Result<Value> {
    match mesh {
        Mesh::Hub => store.get(key),
        Mesh::Person(person) => {
            let text: Option<String> = rusqlite::OptionalExtension::optional(store.connection().query_row(
                "SELECT value FROM person_state WHERE person_id = ? AND key = ?",
                [person, key],
                |row| row.get(0),
            ))?;
            Ok(text
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or(Value::Null))
        }
    }
}

fn mesh_put(store: &Store, mesh: &Mesh, key: &str, value: &Value) -> rusqlite::Result<()> {
    match mesh {
        Mesh::Hub => store.put(key, value),
        Mesh::Person(person) => {
            store.connection().execute(
                "INSERT INTO person_state (person_id, key, value) VALUES (?, ?, ?) \
                 ON CONFLICT(person_id, key) DO UPDATE SET value = excluded.value",
                rusqlite::params![person, key, py::dumps(value, true)],
            )?;
            Ok(())
        }
    }
}

/// A self-hosted hub's devices were one mesh, kept in the kv table; each person's are their own now. Once: the hub's
/// first person keeps all of it, the others the settings (the timer and the focus log were told to everyone, but are
/// not theirs). The old keys stay, for a hub that is put back to the version before.
fn split_mesh(store: &Store, first: &str) -> rusqlite::Result<()> {
    if store.get("mesh_split")? == json!(true) {
        return Ok(());
    }
    let tx = store.connection().unchecked_transaction()?;
    for key in ["settings", "focus_log", "timer"] {
        let kept = store.get(key)?;
        if kept.is_null() {
            continue;
        }
        tx.execute(
            "INSERT INTO person_state (person_id, key, value) \
             SELECT id, ?1, ?2 FROM users WHERE id = ?3 OR ?1 = 'settings' ON CONFLICT DO NOTHING",
            rusqlite::params![key, py::dumps(&kept, true), first],
        )?;
    }
    store.put("mesh_split", &json!(true))?;
    tx.commit()
}

/// When a cloud account's new device first waited for a yes from its devices (`person_state` `recovery_ms`).
pub fn recovery_since(store: &Store, person: &str) -> rusqlite::Result<Option<i64>> {
    Ok(mesh_get(store, &Mesh::Person(person.to_string()), "recovery_ms")?.as_i64())
}

/// Starts (`Some`) or ends (`None`) a cloud account's wait for recovery.
pub fn set_recovery(store: &Store, person: &str, since: Option<i64>) -> rusqlite::Result<()> {
    match since {
        Some(since) => mesh_put(store, &Mesh::Person(person.to_string()), "recovery_ms", &json!(since)),
        None => {
            store.connection().execute(
                "DELETE FROM person_state WHERE person_id = ? AND key = 'recovery_ms'",
                [person],
            )?;
            Ok(())
        }
    }
}

pub struct State {
    pub store: Store,
    /// Each mesh's shared state, loaded as it is first needed.
    pub meshes: HashMap<Mesh, MeshState>,
    /// Each device's open sockets, by connection.
    pub sockets: IndexMap<String, IndexMap<u64, Peer>>,
    pub devices: IndexMap<String, Device>,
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
    pub email_ips: Window,
    /// A cloud hub's mailed codes (six digits) and their limits.
    pub mailed: joining::MailedCodes,
    /// The name given at setup (kv `hub_name`), over the configured one.
    pub hub_name: Option<String>,
    /// The host each device last reached the hub at (its socket's `Host`), for the links of its invites.
    pub hosts: HashMap<String, String>,
    remind_task: Option<AbortHandle>,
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
    pub fn devices_in<'a>(&'a self, mesh: &'a Mesh) -> impl Iterator<Item = &'a Device> + 'a {
        self.devices.values().filter(move |device| match mesh {
            Mesh::Hub => true,
            Mesh::Person(person) => device.user_id == *person,
        })
    }

    /// A mesh's shared state, read from the database the first time.
    pub fn mesh(&mut self, mesh: &Mesh) -> &mut MeshState {
        let State { store, meshes, .. } = self;
        meshes
            .entry(mesh.clone())
            .or_insert_with(|| MeshState::load(store, mesh))
    }
}

pub struct Hub {
    pub config: HubConfig,
    state: Mutex<State>,
    ids: AtomicU64,
    invite_mail: std::sync::OnceLock<Arc<tasks::InviteMailSink>>,
    mail: std::sync::OnceLock<Arc<MailSink>>,
    /// Mails handed to the queue and mails it refused (full, or no mail set up), for the operator.
    pub mails_queued: AtomicU64,
    pub mails_refused: AtomicU64,
    hosted_assistant: std::sync::OnceLock<crate::hosted_openai::Hosted>,
}

/// A database error is logged and the work goes on, as far as it can.
/// A tasks error where only the database can fail (the device sync): as a database error, to be logged. Its
/// text says nothing of the task.
pub fn db_error(error: tasks::Error) -> rusqlite::Error {
    match error {
        tasks::Error::Db(error) => error,
        _ => rusqlite::Error::InvalidParameterName("tasks".into()),
    }
}

pub fn logged<T: Default>(result: rusqlite::Result<T>) -> T {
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

fn object(value: Value) -> Object {
    match value {
        Value::Object(object) => object,
        _ => Object::new(),
    }
}

impl Hub {
    pub fn new(store: Store, config: HubConfig) -> rusqlite::Result<Arc<Hub>> {
        tasks::backfill_due(store.connection(), &config.clock).map_err(db_error)?;
        let legacy_person = if config.cloud.is_none() {
            let first = store.first_user()?;
            split_mesh(&store, &first)?;
            Some(first)
        } else {
            None
        };
        let disabled: HashSet<String> = if config.cloud.is_some() {
            let mut query = store
                .connection()
                .prepare("SELECT id FROM users WHERE disabled_ms IS NOT NULL")?;
            query
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        } else {
            HashSet::new()
        };
        let devices = store
            .devices()?
            .into_iter()
            .map(|device| (device.id.clone(), device))
            .collect();
        let hub_name = match store.get("hub_name")? {
            Value::String(name) if !name.trim().is_empty() => Some(name),
            _ => None,
        };
        let state = State {
            store,
            meshes: HashMap::new(),
            sockets: IndexMap::new(),
            devices,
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
            email_ips: Window::new(joining::EMAIL_CODES_PER_IP, joining::EMAIL_CODES_SECONDS),
            mailed: joining::MailedCodes::default(),
            hub_name,
            hosts: HashMap::new(),
            remind_task: None,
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
            config,
            state: Mutex::new(state),
            ids: AtomicU64::new(1),
            invite_mail: std::sync::OnceLock::new(),
            mail: std::sync::OnceLock::new(),
            mails_queued: AtomicU64::new(0),
            mails_refused: AtomicU64::new(0),
            hosted_assistant: Default::default(),
        });
        hub.first_invite(&mut hub.lock());
        Ok(hub)
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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
        self.mail.set(sink).is_ok()
    }

    /// Mail is set up: a device may sign in with a code by e-mail (`email_signin`).
    pub fn mail_available(&self) -> bool {
        self.mail.get().is_some()
    }

    /// Hands an e-mail to the queue: whether it was taken.
    pub fn send_mail(&self, to: &str, subject: &str, text: &str) -> bool {
        let taken = self.mail.get().is_some_and(|mail| mail(to, subject, text));
        let counter = if taken { &self.mails_queued } else { &self.mails_refused };
        counter.fetch_add(1, Ordering::Relaxed);
        taken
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
    pub fn start(self: &Arc<Self>) {
        let mut st = self.lock();
        // Each person's running timer, so it moves on while none of their devices is connected.
        let running: Vec<String> = logged((|| {
            let mut query = st
                .store
                .connection()
                .prepare("SELECT person_id FROM person_state WHERE key = 'timer'")?;
            query.query_map([], |row| row.get(0))?.collect()
        })());
        for person in running {
            let mesh = Mesh::Person(person);
            if st.mesh(&mesh).timer.ends_at_ms.is_some() {
                self.schedule_timer(&mut st, &mesh);
            }
        }
        self.schedule_reminders(&mut st);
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
    pub fn device_of(&self, st: &State, token: &str) -> Option<Device> {
        if token.is_empty() {
            return None;
        }
        let device = logged(st.store.device_by_token(token))?;
        if st.disabled.contains(&device.user_id) {
            return None;
        }
        Some(st.devices.get(&device.id).cloned().unwrap_or(device))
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
    pub fn first_invite(&self, st: &mut State) -> Option<String> {
        if self.is_cloud() {
            // A cloud hub is never set up from a device: nobody is its owner.
            return None;
        }
        if !st.devices.is_empty() {
            if !logged(st.store.get("first_code")).is_null() {
                logged(st.store.put("first_code", &Value::Null));
                logged(st.store.put("first_code_ms", &Value::Null));
            }
            st.invites.retain(|_, invite| invite.grant != Grant::Setup);
            return None;
        }
        let now = now_ms();
        let made = py::int(Some(&logged(st.store.get("first_code_ms"))));
        let (code, made) = match (logged(st.store.get("first_code")), made) {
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
                logged(st.store.put("first_code", &json!(code)));
                logged(st.store.put("first_code_ms", &json!(now)));
                (code, now)
            }
        };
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
    pub fn live_invites(&self, st: &mut State) -> Vec<Invite> {
        let now = Instant::now();
        st.invites.retain(|_, invite| invite.live(now));
        if st.devices.is_empty() && !st.invites.values().any(|invite| invite.grant == Grant::Setup) {
            self.first_invite(st);
        }
        st.invites.values().cloned().collect()
    }

    /// The owner devices of a mesh.
    pub fn owners(&self, st: &State, mesh: &Mesh) -> Vec<String> {
        st.devices_in(mesh)
            .filter(|device| device.is_owner())
            .map(|device| device.id.clone())
            .collect()
    }

    pub fn to_owners(&self, st: &mut State, mesh: &Mesh, message: &Value) -> usize {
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
        let data = py::dumps(message, false);
        let mut count = 0;
        for (device_id, peers) in &st.sockets {
            let Some(device) = st.devices.get(device_id) else {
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
            for peer in peers.values() {
                if peer.send(Outgoing::Text(data.clone())).is_ok() {
                    count += 1;
                }
            }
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
        let mesh = self.mesh_of_id(st, device_id);
        if let Some(listed) = self
            .device_list(st, &mesh)
            .into_iter()
            .find(|item| item["id"] == device_id)
        {
            self.send(st, &mesh, &json!({"t": "device", "device": listed}), "all", None, None);
        }
    }

    // The timer: one for each mesh

    pub fn timer_changed(self: &Arc<Self>, st: &mut State, mesh: &Mesh, transition: Option<Transition>) {
        let state = st.mesh(mesh);
        let (dump, now_state) = (state.timer.dump(), state.timer.state(now_ms()));
        logged(mesh_put(&st.store, mesh, "timer", &dump));
        let mut message = json!({"t": "timer", "state": now_state});
        if let Some((finished, next)) = transition {
            message["finished"] = json!(finished.as_str());
            message["next"] = json!(next.as_str());
        }
        self.send(st, mesh, &message, "all", None, None);
        self.schedule_timer(st, mesh);
    }

    fn schedule_timer(self: &Arc<Self>, st: &mut State, mesh: &Mesh) {
        let state = st.mesh(mesh);
        if let Some(task) = state.timer_task.take() {
            task.abort();
        }
        if let Some(at) = state.timer.ends_at_ms {
            let hub = Arc::clone(self);
            let woken = mesh.clone();
            state.timer_task = Some(tokio::spawn(async move { hub.timer_wake(woken, at).await }).abort_handle());
        }
    }

    async fn timer_wake(self: Arc<Self>, mesh: Mesh, at: i64) {
        sleep_until_ms(at).await;
        let mut st = self.lock();
        let state = st.mesh(&mesh);
        let lasted = state.timer.duration_ms;
        if let Some(transition) = state.timer.tick(now_ms()) {
            state.timer_task = None;
            if transition.0 == Phase::Focus {
                self.focus_done(&mut st, &mesh, lasted);
            }
            self.timer_changed(&mut st, &mesh, Some(transition));
        }
    }

    /// A focus session ran to its end: kept for the statistics, and told.
    pub fn focus_done(&self, st: &mut State, mesh: &Mesh, lasted_ms: i64) {
        let now = now_ms();
        let entry = json!({"end_ms": now, "minutes": py::round(lasted_ms as f64 / 60_000.0).max(1)});
        let since = now - FOCUS_DAYS * 24 * 3600 * 1000;
        let state = st.mesh(mesh);
        state.focus_log.retain(|kept| {
            kept.get("end_ms")
                .and_then(Value::as_i64)
                .is_some_and(|end| end >= since)
        });
        state.focus_log.push(entry.clone());
        let log = Value::Array(state.focus_log.clone());
        logged(mesh_put(&st.store, mesh, "focus_log", &log));
        self.send(st, mesh, &json!({"t": "focus_log", "entry": entry}), "all", None, None);
    }

    // Shared settings: each key's last word wins.

    pub fn settings_changed(&self, st: &mut State, mesh: &Mesh, data: &Object) {
        let mut merged = st.mesh(mesh).settings.clone();
        merged.extend(data.clone());
        let merged = Value::Object(merged);
        if py::dumps(&merged, true).len() > SETTINGS_MAX {
            return;
        }
        logged(mesh_put(&st.store, mesh, "settings", &merged));
        self.send(st, mesh, &json!({"t": "settings", "data": merged}), "all", None, None);
        st.mesh(mesh).settings = object(merged);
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

    pub fn schedule_reminders(self: &Arc<Self>, st: &mut State) {
        if let Some(task) = st.remind_task.take() {
            task.abort();
        }
        let hub = Arc::clone(self);
        st.remind_task = Some(tokio::spawn(async move { hub.remind().await }).abort_handle());
    }

    /// Waits for the next reminder (a task's own, else its due time) and sends each as it comes. What came due
    /// while the hub was off is sent as it starts.
    async fn remind(self: Arc<Self>) {
        let mut last = {
            let st = self.lock();
            match py::int(Some(&logged(st.store.get("reminded_ms")))) {
                Some(last) => last,
                None => {
                    let now = now_ms();
                    logged(st.store.put("reminded_ms", &json!(now)));
                    now
                }
            }
        };
        loop {
            let first = {
                let st = self.lock();
                logged(tasks::reminders_after(st.store.connection(), last).map_err(db_error))
                    .first()
                    .map(|(at, _)| *at)
            };
            let Some(at) = first else { return };
            sleep_until_ms(at).await;
            let st = self.lock();
            let now = now_ms();
            let clock = self.config.clock.clone();
            for (at, task) in logged(tasks::reminders_after(st.store.connection(), last).map_err(db_error)) {
                if at > now {
                    break;
                }
                let count = self.remind_of(&st, &task);
                let reminded = tasks::reminded(st.store.connection(), &clock, &task, at, now, count);
                if let Some(moved) = logged(reminded.map_err(db_error)) {
                    // A repeating reminder moved on: the devices learn its next time (it is after `now`, so this
                    // loop finds it next round).
                    self.send_space(
                        &st,
                        &moved.space_id,
                        &json!({"t": "task", "op": "put", "task": moved.wire()}),
                    );
                }
            }
            last = now;
            logged(st.store.put("reminded_ms", &json!(last)));
        }
    }

    /// A reminder to the devices of the people it rings for (`tasks::reminded_people`; and the first hub's listeners, if the hub's
    /// first person is one of them): to how many it went.
    fn remind_of(&self, st: &State, task: &tasks::Task) -> usize {
        let title = task.title.as_str();
        let data = json!({"app": "Ondaero", "title": "Reminder", "text": title, "code": "reminder",
                          "args": {"title": title, "task_id": task.id}});
        let users = logged(tasks::reminded_people(st.store.connection(), task).map_err(db_error));
        let mut count = self.send_users(
            st,
            &users,
            &json!({"t": "event", "from": "hub", "kind": "note", "data": data}),
        );
        let first = logged(st.store.first_user());
        if users.contains(&first) {
            let line = format!(
                "/note?{}",
                py::urlencode([("app", "Ondaero"), ("title", "Reminder"), ("text", title)])
            );
            for listener in &st.legacy {
                if listener.queue.try_send(Some(line.clone())).is_ok() {
                    count += 1;
                }
            }
        }
        count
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
        let Some(Value::String(kind)) = message.get("t") else {
            return;
        };
        if kind == "assistant_chat" && self.ask_hosted_assistant(device_id, &message) {
            return;
        }
        // Asking the first hub's phone waits on the network: done outside the lock.
        let ask_phone = {
            let mut st = self.lock();
            let Some(device) = st.devices.get(device_id).cloned() else {
                return;
            };
            let mesh = self.mesh_of(&device);
            match kind.as_str() {
                "event" => {
                    let data = match message.get("data") {
                        Some(Value::Object(data)) => data.clone(),
                        Some(data) if py::truthy(data) => return,
                        _ => Object::new(),
                    };
                    self.event(&mut st, &device, &py::text_of(&message, "kind", ""), &data);
                    None
                }
                "settings" => {
                    if let Some(Value::Object(data)) = message.get("data") {
                        self.settings_changed(&mut st, &mesh, data);
                    }
                    None
                }
                "hello" => {
                    // What the device is and which commands it runs (devices show them; others are not sent to it).
                    let platform = py::text_of(&message, "platform", "");
                    let app_version = py::text_of(&message, "app_version", "");
                    if self.is_cloud()
                        && let Some(zone) = message.get("tz").and_then(Value::as_str)
                        && tasks::valid_time_zone(zone)
                    {
                        logged(tasks::set_time_zone(st.store.connection(), &device.user_id, zone).map_err(db_error));
                    }
                    let State { store, devices, .. } = &mut *st;
                    if let Some(kept) = devices.get_mut(device_id) {
                        logged(store.describe(kept, &platform, &app_version));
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
                    self.device_changed(&st, device_id);
                    None
                }
                "command" => self.command(&mut st, &device, &message),
                "media" => {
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
                    None
                }
                "timer" => {
                    let args = match message.get("args") {
                        Some(Value::Object(args)) => args.clone(),
                        _ => Object::new(),
                    };
                    let action = py::text_of(&message, "action", "");
                    let transition = st.mesh(&mesh).timer.apply(&action, &args, now_ms());
                    self.timer_changed(&mut st, &mesh, transition);
                    None
                }
                "task" => {
                    self.task(&mut st, &device, &message);
                    None
                }
                "assistant_chat" => {
                    // Not the person the hosted assistant is set up for (or none is): refused, and nothing kept.
                    if let Some(refusal) = assistant_refusal(&message) {
                        self.send_device(&st, &device.id, &refusal);
                    }
                    None
                }
                "team" => {
                    self.team(&st, &device, &message);
                    None
                }
                "profile" => {
                    self.profile(&mut st, &device, &message);
                    None
                }
                "comment" => {
                    self.comment(&st, &device, &message);
                    None
                }
                "comments" => {
                    let task_id = py::text_of(&message, "task_id", "");
                    let items = tasks::comments_of(st.store.connection(), &device.user_id, &task_id);
                    let reply = match logged(items.map_err(db_error)) {
                        Some(items) => json!({"t": "comments", "task_id": task_id, "items": items}),
                        None => json!({"t": "comments", "task_id": task_id, "items": [], "error": "not_found"}),
                    };
                    self.send_device(&st, device_id, &reply);
                    None
                }
                "list" => {
                    let put = match message.get("list") {
                        Some(Value::Object(list)) => list.clone(),
                        _ => Object::new(),
                    };
                    match message.get("op").and_then(Value::as_str) {
                        Some("put") => {
                            let kept = tasks::device_list_put(st.store.connection(), &device.user_id, &put);
                            if let Some(list) = logged(kept.map_err(db_error)) {
                                self.list_put(&st, &list);
                            }
                        }
                        Some("delete") => self.device_list_delete(&mut st, &device, &message),
                        _ => {}
                    }
                    None
                }
                "rename" => {
                    let name = py::clean(&py::text_of(&message, "name", ""), 40);
                    if !name.is_empty() {
                        logged(st.store.rename_device(device_id, &name));
                        if let Some(kept) = st.devices.get_mut(device_id) {
                            kept.name = name;
                        }
                    }
                    self.device_changed(&st, device_id);
                    None
                }
                _ => None,
            }
        };
        if let Some((name, sent)) = ask_phone {
            let reached = self.tell_phone().await;
            let mut st = self.lock();
            if name == "reject" {
                let mesh = self.mesh_of_id(&st, device_id);
                self.call_ended(&mut st, &mesh);
            }
            tracing::info!("{} asks {name} ({} sent)", device_id, sent + usize::from(reached));
        }
    }

    /// A command from `device` to others; `Some((name, sent))` when the first hub's phone is still to be asked.
    fn team(&self, st: &State, device: &Device, message: &Object) {
        let Some(request_id) = message
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= 128)
        else {
            return;
        };
        let op = message.get("op").and_then(Value::as_str).unwrap_or("");
        let actor = tasks::device_actor(&device.user_id);
        let db = st.store.connection();
        let field = |key| {
            message
                .get(key)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.len() <= 400)
                .ok_or_else(|| tasks::invalid(key, "a non-empty string is needed"))
        };
        let result: tasks::Result<Value> = (|| match op {
            "plan_list" => {
                let plan: Vec<Value> = tasks::personal_plan(db, &actor)?
                    .into_iter()
                    .map(|(task_id, day)| json!({"task_id":task_id,"day":day}))
                    .collect();
                Ok(json!(plan))
            }
            "plan_set" => {
                let task_id = field("task_id")?;
                let day = match message.get("day") {
                    Some(Value::Null) => None,
                    Some(Value::String(day)) => Some(day.as_str()),
                    _ => return Err(tasks::invalid("day", "provide a date or null")),
                };
                tasks::set_personal_plan(db, &actor, task_id, day)?;
                self.send_users(
                    st,
                    std::slice::from_ref(&actor.user_id),
                    &json!({"t":"team_plan_changed","task_id":task_id,"day":day}),
                );
                Ok(json!({"task_id":task_id,"day":day}))
            }

            "space_create" => {
                let (space, list) = tasks::create_space(db, &actor, field("name")?)?;
                self.member_put(st, &space, &actor.user_id, true);
                Ok(json!({"space_id": space, "list": list.wire()}))
            }
            "invite_email" => {
                tasks::queue_email_invite(
                    db,
                    &actor,
                    field("space_id")?,
                    field("email")?,
                    field("role")?,
                    self.invite_mail.get().map(|queue| queue.as_ref()),
                )?;
                Ok(json!({"status":"queued"}))
            }
            "invite_email_claim" => {
                let (space, joined) = tasks::claim_email_invite(db, &actor, field("code")?)?;
                if joined {
                    self.member_put(st, &space, &actor.user_id, true);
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
                )? {
                    self.send_users(st, &[user], &json!({"t":"team_invites_changed"}));
                }
                Ok(json!({"status":"processed"}))
            }
            "invite_create" => {
                let person = field("person_id")?;
                let invite = tasks::create_space_invite(db, &actor, field("space_id")?, person, field("role")?)?;
                self.send_users(st, &[person.to_string()], &json!({"t":"team_invites_changed"}));
                Ok(invite)
            }
            "invites_list" => Ok(json!(tasks::space_invites(db, &actor)?)),
            "invite_accept" => {
                let (space, joined) = tasks::accept_space_invite(db, &actor, field("invite_id")?)?;
                if joined {
                    self.member_put(st, &space, &actor.user_id, true);
                }
                self.send_users(
                    st,
                    std::slice::from_ref(&actor.user_id),
                    &json!({"t":"team_invites_changed"}),
                );
                Ok(json!({"space_id": space, "joined": joined}))
            }
            "invite_revoke" => {
                tasks::revoke_space_invite(db, &actor, field("invite_id")?)?;
                Ok(json!({}))
            }
            "person_invite_create" if self.is_cloud() => {
                // People join a cloud hub by signing up; they share through workspace invitations.
                Err(tasks::Error::Forbidden("people sign up themselves".into()))
            }
            "person_invite_create" => self.person_invite(st, device, &actor, message),
            "person_invites_list" => Ok(json!(tasks::person_invites(db, &actor, self.hub_owner(device))?)),
            "person_invite_revoke" => {
                tasks::revoke_person_invite(db, &actor, self.hub_owner(device), field("invite_id")?)?;
                Ok(json!({}))
            }
            _ => Err(tasks::invalid("op", "unsupported team operation")),
        })();
        let reply = match result {
            Ok(result) => json!({"t":"team_result","request_id":request_id,"op":op,"ok":true,"result":result}),
            Err(error) => {
                let code = match error {
                    tasks::Error::NotFound(_) => "not_found",
                    tasks::Error::Scope | tasks::Error::Forbidden(_) => "forbidden",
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
        self.send_device(st, &device.id, &reply);
    }

    /// `person_invite_create`: an invitation of someone new, `{id, code, link, expires_ms, emailed}`. The code is
    /// kept only as the hash of the proof it makes, and goes only to the asking device (and to the invitee's
    /// e-mail, if given and mail is set up).
    fn person_invite(
        &self,
        st: &State,
        device: &Device,
        actor: &tasks::Actor,
        message: &Object,
    ) -> tasks::Result<Value> {
        let db = st.store.connection();
        let new = tasks::new_person(db, actor, self.hub_owner(device), message)?;
        let code = joining::new_code();
        let proof = joining::proof(&code, &self.config.fingerprint);
        let mut made = tasks::add_person_invite(db, actor, &new, &crate::store::digest(&proof))?;
        let (shown, link) = (joining::shown(&code), self.join_link(st, &device.id, &code));
        let emailed = match &new.email {
            Some(email) if self.mail_available() => {
                let inviter = one_line(&tasks::user_name(db, &actor.user_id)?.unwrap_or_default());
                let lang = tasks::person_lang(db, &actor.user_id)?.unwrap_or_default();
                let mail = crate::letter::person_invite(lang, &inviter, &one_line(&self.name(st)), &shown, &link);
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
    fn profile(&self, st: &mut State, device: &Device, message: &Object) {
        let text = |key: &str| match message.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.as_str())),
            Some(_) => Err(tasks::invalid(key, "a string")),
        };
        let mut pending = false;
        let result = text("name").and_then(|name| {
            let email = text("email")?;
            if self.is_cloud() {
                let change = self.email_change(st, &device.user_id, email, text("email_code")?)?;
                pending = change == EmailChange::Pending;
                return tasks::set_profile(st.store.connection(), &device.user_id, name, None);
            }
            tasks::set_profile(st.store.connection(), &device.user_id, name, email)
        });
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
        self.send_device(st, &device.id, &reply);
        // The answer first, then what every device of the person (this one too) and the spaces hear.
        if changed {
            self.profile_changed(st, &device.user_id);
        }
    }

    /// A cloud account's e-mail changes only with a code mailed to the new address: `email` asks for one (whoever
    /// has the address or not, the answer is the same), `code` (as typed) confirms it. An address someone else has
    /// is refused as `invalid` only once the code is proven, so only the mailbox's owner may learn it. The address
    /// is the account's: it is never removed.
    pub fn email_change(
        &self,
        st: &mut State,
        person: &str,
        email: Option<&str>,
        code: Option<&str>,
    ) -> tasks::Result<EmailChange> {
        let key = format!("email:{person}");
        if let Some(code) = code.map(str::trim).filter(|code| !code.is_empty()) {
            let binding = self.binding();
            let Some(joining::Purpose::Email(address)) =
                st.mailed.prove(&key, &joining::proof(code, &binding), &binding)
            else {
                return Err(tasks::invalid("email_code", "wrong or expired code"));
            };
            let tx = st.store.connection().unchecked_transaction()?;
            let old = tasks::me_wire(&tx, person)?["email"].as_str().map(str::to_string);
            match tasks::set_profile(&tx, person, None, Some(&address)) {
                Ok(_) => {}
                Err(tasks::Error::EmailTaken) => return Err(tasks::invalid("email", "this address cannot be used")),
                Err(error) => return Err(error),
            }
            if let Some(old) = old.filter(|old| *old != address) {
                // No change that the old mailbox does not hear of.
                self.email_changed(&st.store, person, &old)?;
            }
            tx.commit()?;
            return Ok(EmailChange::Changed);
        }
        let Some(email) = email else {
            return Ok(EmailChange::None);
        };
        let address = tasks::clean_email(email).ok_or_else(|| tasks::invalid("email", "not an e-mail address"))?;
        let current = tasks::me_wire(st.store.connection(), person)?["email"]
            .as_str()
            .map(str::to_string);
        if current.as_deref() == Some(address.as_str()) {
            return Ok(EmailChange::None);
        }
        if !st.email_codes.take(&address) || !st.mailed.mails.take("hub") {
            return Err(tasks::invalid(
                "mail_rate_limit",
                "too many codes asked for, wait an hour",
            ));
        }
        let code = st.mailed.issue(&key, joining::Purpose::Email(address.clone()));
        let lang = tasks::person_lang(st.store.connection(), person)?.unwrap_or_default();
        let mail = crate::letter::email_change(lang, &code);
        if !self.send_mail(&address, &mail.subject, &mail.text) {
            st.mailed.forget(&key);
            tracing::warn!("an e-mail change code could not be queued");
            return Err(tasks::invalid("mail_failed", "the code could not be sent"));
        }
        Ok(EmailChange::Pending)
    }

    /// Tells the mailbox an account's e-mail was changed from, with a link that takes the account back.
    fn email_changed(&self, store: &Store, person: &str, old: &str) -> tasks::Result<()> {
        let secret = crate::random::token_urlsafe(32);
        let mut undos = email_undos(store, person)?;
        undos.push(json!({"hash": crate::store::digest(&secret), "email": old,
                          "until_ms": now_ms() + joining::EMAIL_UNDO_MS}));
        mesh_put(
            store,
            &Mesh::Person(person.to_string()),
            "email_undo",
            &Value::Array(undos),
        )?;
        let lang = tasks::person_lang(store.connection(), person)?.unwrap_or_default();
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
    pub fn email_undo(&self, st: &mut State, token: &str) -> rusqlite::Result<EmailUndo> {
        let Some((person, email)) = email_undo_of(&st.store, token)? else {
            return Ok(EmailUndo::Unknown);
        };
        let mesh = Mesh::Person(person.clone());
        let devices: Vec<String> = st.devices_in(&mesh).map(|device| device.id.clone()).collect();
        let tx = st.store.connection().unchecked_transaction()?;
        match tasks::set_profile(&tx, &person, None, Some(&email)) {
            Ok(_) => {}
            Err(tasks::Error::EmailTaken) => return Ok(EmailUndo::Taken),
            Err(error) => return Err(db_error(error)),
        }
        tx.execute("DELETE FROM devices WHERE user_id = ?", [&person])?;
        tasks::revoke_everything(&tx, &person)?;
        tx.execute(
            "DELETE FROM person_state WHERE person_id = ? AND key IN ('email_undo', 'recovery_ms')",
            [&person],
        )?;
        tx.commit()?;
        for device in &devices {
            st.devices.shift_remove(device);
            st.media.shift_remove(device);
            for peer in st.sockets.shift_remove(device).unwrap_or_default().values() {
                let _ = peer.send(Outgoing::Close(4001, "removed"));
            }
        }
        st.joins.retain(|_, pending| pending.mesh != mesh);
        st.invites
            .retain(|_, invite| !matches!(&invite.grant, Grant::Asked(by) if devices.contains(by)));
        st.mailed.forget(&format!("email:{person}"));
        st.mailed.forget(&format!("delete:{person}"));
        self.profile_changed(st, &person);
        tracing::info!("an account was taken back by its earlier e-mail");
        Ok(EmailUndo::Done)
    }

    /// A person's name or e-mail changed: their devices get `me`, and the spaces they are in a `member` put.
    pub fn profile_changed(&self, st: &State, person: &str) {
        let db = st.store.connection();
        let mut me = logged(tasks::me_wire(db, person).map_err(db_error));
        if !me.is_object() {
            return;
        }
        me["t"] = json!("me");
        self.send_users(st, &[person.to_string()], &me);
        for (space, _, _) in logged(tasks::spaces(db, person).map_err(db_error)) {
            if let Some(member) = logged(tasks::member_wire(db, &space, person).map_err(db_error)) {
                self.send_space(st, &space, &json!({"t": "member", "op": "put", "member": member}));
            }
        }
    }

    /// A device came in at once with a person's code (`via`: `email` or `invite`): every owner device is told.
    pub fn signed_in(&self, st: &mut State, device: &Device, via: &str) {
        let name = logged(tasks::user_name(st.store.connection(), &device.user_id).map_err(db_error));
        let told = json!({"t": "device_signed_in", "device": device.public(false), "person_id": device.user_id,
                          "person_name": name, "via": via});
        if self.is_cloud() {
            let mesh = self.mesh_of(device);
            // Every other device of the account, and its mailbox.
            self.send(st, &mesh, &told, "others", Some(&device.id), None);
            self.mail_signed_in(st, device);
            return;
        }
        self.to_owners(st, &Mesh::Hub, &told);
    }

    /// A cloud account's mailbox hears of each new sign-in (nothing of the device but its kind and system).
    pub fn mail_signed_in(&self, st: &State, device: &Device) {
        let email = logged(tasks::me_wire(st.store.connection(), &device.user_id).map_err(db_error))["email"]
            .as_str()
            .map(str::to_string);
        let Some(email) = email else { return };
        let platform = one_line(&device.platform);
        let what = if platform.is_empty() {
            device.kind.clone()
        } else {
            format!("{}, {platform}", device.kind)
        };
        let lang =
            logged(tasks::person_lang(st.store.connection(), &device.user_id).map_err(db_error)).unwrap_or_default();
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
        st.devices.values().filter(|device| device.user_id == person).count()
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
            let level = level.clamp(0, 100);
            let charging = values
                .get("charging")
                .is_some_and(|value| ["1", "true", "True"].contains(&value.as_str()));
            let before = device.battery;
            let State { store, devices, .. } = &mut *st;
            let Some(kept) = devices.get_mut(&device.id) else {
                return;
            };
            logged(store.set_battery(kept, level, charging));
            let kept = kept.clone();
            self.battery_news(st, &kept, before, level, charging);
            self.device_changed(st, &kept.id);
            if self.mesh_of(&kept) != self.legacy_mesh(st) {
                return;
            }
            if kept.kind == "phone" {
                self.legacy_send(
                    st,
                    &format!("/battery?{}", py::urlencode([("level", level.to_string())])),
                    Some("battery"),
                );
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

    pub fn call_ended(&self, st: &mut State, mesh: &Mesh) {
        if *mesh == self.legacy_mesh(st) {
            st.ringing = None;
            self.legacy_send(st, "/call?state=end", None);
        }
        let ended = json!({"t": "event", "from": "hub", "kind": "call", "data": {"state": "end"}});
        self.send(st, mesh, &ended, "all", None, None);
    }

    fn task(self: &Arc<Self>, st: &mut State, device: &Device, message: &Object) {
        let clock = self.config.clock.clone();
        if message.get("op").and_then(Value::as_str) == Some("delete") {
            let task_id = py::text_of(message, "id", "");
            let updated = py::int_or(message, "updated_ms", now_ms());
            let deleted = tasks::device_delete(st.store.connection(), &device.user_id, &task_id, updated);
            if let Some(space) = logged(deleted.map_err(db_error)) {
                let told = json!({"t": "task", "op": "delete", "id": task_id, "updated_ms": updated});
                self.send_space(st, &space, &told);
                self.schedule_reminders(st);
            }
            return;
        }
        let put = match message.get("task") {
            Some(Value::Object(task)) => task.clone(),
            Some(task) if py::truthy(task) => return,
            _ => Object::new(),
        };
        let kept = tasks::device_put(st.store.connection(), &device.user_id, &clock, &put);
        if let Some(changed) = logged(kept.map_err(db_error)) {
            self.task_changed(st, &changed);
        }
    }

    // Tasks changed through the API, MCP or a device

    /// Tells the devices of the task's space (and of the space it left) and moves the reminders.
    pub fn task_changed(self: &Arc<Self>, st: &mut State, changed: &tasks::Changed) {
        let (task, left) = (&changed.task, changed.left_space.as_deref());
        self.send_space(
            st,
            &task.space_id,
            &json!({"t": "task", "op": "put", "task": task.wire()}),
        );
        if let Some(left) = left {
            let gone = json!({"t": "task", "op": "delete", "id": task.id, "updated_ms": task.updated_ms});
            let staying = logged(tasks::members(st.store.connection(), &task.space_id).map_err(db_error));
            let users: Vec<String> = logged(tasks::members(st.store.connection(), left).map_err(db_error))
                .into_iter()
                .filter(|user| !staying.contains(user))
                .collect();
            self.send_users(st, &users, &gone);
        }
        if let Some(old) = &changed.left_list {
            let db = st.store.connection();
            let current = logged(tasks::members(db, &format!("board:{}", task.list_id)).map_err(db_error));
            let lost: Vec<_> = logged(tasks::guests(db, old).map_err(db_error))
                .into_iter()
                .filter(|p| !current.contains(p))
                .collect();
            self.send_users(
                st,
                &lost,
                &json!({"t":"task","op":"delete","id":task.id,"updated_ms":task.updated_ms}),
            );
        }
        if !changed.assigned.is_empty() {
            let db = st.store.connection();
            let by = logged(tasks::user_name(db, &changed.by).map_err(db_error)).unwrap_or_default();
            let data = json!({"app": "Ondaero", "title": "Assigned to you", "text": task.title, "code": "assigned",
                              "args": {"title": task.title, "task_id": task.id, "by": by}});
            self.send_users(
                st,
                &changed.assigned,
                &json!({"t": "event", "from": "hub", "kind": "note", "data": data}),
            );
        }
        self.schedule_reminders(st);
    }

    /// A person was put in a space or given another role there. Everyone there hears of it; someone new to it also
    /// gets the space, its people, lists and tasks.
    pub fn member_put(&self, st: &State, space: &str, person: &str, new: bool) {
        let db = st.store.connection();
        let Some(member) = logged(tasks::member_wire(db, space, person).map_err(db_error)) else {
            return;
        };
        self.send_space(st, space, &json!({"t": "member", "op": "put", "member": member}));
        if !new {
            return;
        }
        let people = [person.to_string()];
        let team = logged(tasks::team_of(db, person).map_err(db_error));
        if let Some(info) = team["spaces"]
            .as_array()
            .and_then(|spaces| spaces.iter().find(|info| info["id"] == space))
        {
            self.send_users(st, &people, &json!({"t": "space", "op": "put", "space": info}));
        }
        for other in logged(tasks::members(db, space).map_err(db_error)) {
            if let Some(member) = logged(tasks::member_wire(db, space, &other).map_err(db_error)) {
                self.send_users(st, &people, &json!({"t": "member", "op": "put", "member": member}));
            }
        }
        for list in logged(tasks::lists_of(db, person).map_err(db_error)) {
            if list.space_id == space {
                self.send_users(st, &people, &json!({"t": "list", "op": "put", "list": list.wire()}));
            }
        }
        for task in logged(tasks::tasks_of(db, person).map_err(db_error)) {
            if task.space_id == space {
                self.send_users(st, &people, &json!({"t": "task", "op": "put", "task": task.wire()}));
            }
        }
    }

    /// A person left a space: they and everyone there hear of it, and the tasks they were assigned to are sent again.
    pub fn member_removed(self: &Arc<Self>, st: &mut State, space: &str, person: &str, changed: &[tasks::Task]) {
        let gone = json!({"t": "member", "op": "delete", "space_id": space, "person_id": person});
        self.send_space(st, space, &gone);
        self.send_users(st, &[person.to_string()], &gone);
        for task in changed {
            self.send_space(st, space, &json!({"t": "task", "op": "put", "task": task.wire()}));
        }
        self.schedule_reminders(st);
    }

    /// A list (and its tasks) deleted: the space's devices hear of each task and then the list, the reminders move,
    /// and the files of its tasks' attachments are removed.
    pub fn list_deleted(self: &Arc<Self>, st: &mut State, gone: &tasks::DeletedList) {
        for (task, updated) in &gone.tasks {
            let told = json!({"t": "task", "op": "delete", "id": task, "updated_ms": updated});
            self.send_space(st, &gone.space_id, &told);
        }
        let told = json!({"t": "list", "op": "delete", "id": gone.id, "updated_ms": gone.updated_ms});
        self.send_space(st, &gone.space_id, &told);
        self.schedule_reminders(st);
        if let (false, Some(data)) = (gone.attachments.is_empty(), self.config.data_dir.clone()) {
            let ids = gone.attachments.clone();
            tokio::task::spawn_blocking(move || {
                for id in ids {
                    let _ = std::fs::remove_file(data.join("attachments").join(id));
                }
            });
        }
    }

    /// `{"t":"list","op":"delete"}` from a device. It always hears back with `list_result`. A delete that did not
    /// take (refused, or older than the list's last change) while the list is still there sends the device the
    /// list and its tasks again, so a device that deleted them at once gets them back.
    fn device_list_delete(self: &Arc<Self>, st: &mut State, device: &Device, message: &Object) {
        let id = py::cut(&py::text_of(message, "id", ""), 64);
        let updated = py::int_or(message, "updated_ms", now_ms());
        let result = tasks::delete_list(
            st.store.connection(),
            &tasks::device_actor(&device.user_id),
            &id,
            updated,
        );
        let error = match result {
            Ok(Some(gone)) => {
                self.list_deleted(st, &gone);
                None
            }
            Ok(None) => {
                self.list_restored(st, device, &id);
                None
            }
            Err(error) => {
                self.list_restored(st, device, &id);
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
        self.send_device(st, &device.id, &reply);
    }

    /// The list `id` and its tasks, to one device, if its person still sees the list.
    fn list_restored(&self, st: &State, device: &Device, id: &str) {
        let db = st.store.connection();
        let lists = logged(tasks::lists_of(db, &device.user_id).map_err(db_error));
        let Some(list) = lists.iter().find(|list| list.id == id) else {
            return;
        };
        self.send_device(st, &device.id, &json!({"t": "list", "op": "put", "list": list.wire()}));
        for task in logged(tasks::tasks_of(db, &device.user_id).map_err(db_error)) {
            if task.list_id == id {
                self.send_device(st, &device.id, &json!({"t": "task", "op": "put", "task": task.wire()}));
            }
        }
    }

    /// A list changed: first the tasks its change of columns moved (each a `task` put), then the list.
    pub fn list_put(&self, st: &State, changed: &tasks::ListChanged) {
        for task in &changed.moved {
            self.send_space(
                st,
                &task.space_id,
                &json!({"t": "task", "op": "put", "task": task.wire()}),
            );
        }
        self.list_changed(st, &changed.list);
    }

    pub fn list_changed(&self, st: &State, list: &tasks::List) {
        self.send_space(
            st,
            &list.space_id,
            &json!({"t": "list", "op": "put", "list": list.wire()}),
        );
    }

    /// A comment put or deleted on a device: everyone in the task's space hears of it.
    fn comment(&self, st: &State, device: &Device, message: &Object) {
        let db = st.store.connection();
        if message.get("op").and_then(Value::as_str) == Some("delete") {
            let id = py::text_of(message, "id", "");
            if let Some((task_id, space)) = logged(tasks::comment_delete(db, &device.user_id, &id).map_err(db_error)) {
                let told = json!({"t": "comment", "op": "delete", "id": id, "task_id": task_id});
                self.send_space(st, &space, &told);
            }
            return;
        }
        let put = match message.get("comment") {
            Some(Value::Object(comment)) => comment.clone(),
            _ => return,
        };
        if let Some((comment, space)) = logged(tasks::comment_put(db, &device.user_id, &put).map_err(db_error)) {
            self.send_space(st, &space, &json!({"t": "comment", "op": "put", "comment": comment}));
        }
    }

    /// `message` to every socket of one device.
    pub fn send_device(&self, st: &State, device_id: &str, message: &Value) {
        let data = py::dumps(message, false);
        for peer in st.sockets.get(device_id).into_iter().flat_map(|peers| peers.values()) {
            let _ = peer.send(Outgoing::Text(data.clone()));
        }
    }

    /// `message` to the devices of the people in `space`: how many sockets it went to.
    pub fn send_space(&self, st: &State, space: &str, message: &Value) -> usize {
        let db = st.store.connection();
        let users = logged(tasks::members(db, space).map_err(db_error));
        let sent = self.send_users(st, &users, message);
        let Some(list) = logged(tasks::board_for_event(db, message).map_err(db_error)) else {
            return sent;
        };
        let guests = logged(tasks::guests(db, &list).map_err(db_error));
        if guests.is_empty() {
            return sent;
        }
        let mut scoped = message.clone();
        for field in ["task", "list"] {
            if scoped[field].is_object() {
                scoped[field]["space_id"] = json!(format!("board:{list}"))
            }
        }
        sent + self.send_users(st, &guests, &scoped)
    }

    pub fn send_users(&self, st: &State, users: &[String], message: &Value) -> usize {
        let data = py::dumps(message, false);
        let mut count = 0;
        for (device_id, peers) in &st.sockets {
            if !st
                .devices
                .get(device_id)
                .is_some_and(|device| users.contains(&device.user_id))
            {
                continue;
            }
            for peer in peers.values() {
                if peer.send(Outgoing::Text(data.clone())).is_ok() {
                    count += 1;
                }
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

    /// The device asking to join comes in: a device of its own, and its token kept for it to fetch once.
    /// Lets the asking device in, as `person`'s (none: the hub's first person).
    pub fn admit(&self, st: &mut State, join_id: &str, person: Option<&str>) -> rusqlite::Result<()> {
        let Some(pending) = st.joins.get(join_id) else {
            return Ok(());
        };
        let (device, token) = st.store.add_device(
            &pending.name,
            &pending.kind,
            &pending.role,
            &pending.platform,
            &pending.app_version,
            person,
        )?;
        st.devices.insert(device.id.clone(), device.clone());
        if let Some(pending) = st.joins.get_mut(join_id) {
            pending.device = Some(device);
            pending.token = Some(token);
            pending.status = Status::Approved;
            pending.changed.send_replace(true);
        }
        self.first_invite(st);
        Ok(())
    }

    /// A request to join, as owners get it: with the people on the hub, one of whom the device will be.
    pub fn join_request(&self, st: &State, pending: &crate::joining::Join) -> Value {
        let mut request = pending.request();
        if let Mesh::Person(person) = &pending.mesh {
            // A cloud account's device: it can only be that account's.
            let name = logged(tasks::user_name(st.store.connection(), person).map_err(db_error));
            request["people"] = json!([{"id": person, "name": name}]);
            return request;
        }
        request["people"] = json!(logged(tasks::people(st.store.connection()).map_err(db_error)));
        request
    }

    /// A device taken away (its token stops working at once): its sockets close with `code`, and its mesh hears of
    /// it. Whether it was there.
    pub fn remove_device(
        &self,
        st: &mut State,
        device_id: &str,
        code: u16,
        reason: &'static str,
    ) -> rusqlite::Result<bool> {
        let mesh = self.mesh_of_id(st, device_id);
        if !st.store.remove_device(device_id)? {
            return Ok(false);
        }
        st.devices.shift_remove(device_id);
        st.media.shift_remove(device_id);
        for peer in st.sockets.shift_remove(device_id).unwrap_or_default().values() {
            let _ = peer.send(Outgoing::Close(code, reason));
        }
        self.send(
            st,
            &mesh,
            &json!({"t": "device_removed", "id": device_id}),
            "all",
            None,
            None,
        );
        Ok(true)
    }

    /// Deletes a cloud account (`tasks::delete_account`): its devices' sockets close (4003 `account_deleted`), the
    /// spaces it shared hear that it left (and who owns them now), and its files and those of spaces gone with it
    /// are removed. Whether there was such a person.
    pub fn delete_account(self: &Arc<Self>, st: &mut State, person: &str) -> rusqlite::Result<bool> {
        let gone = match tasks::delete_account(st.store.connection(), person) {
            Ok(Some(gone)) => gone,
            Ok(None) => return Ok(false),
            Err(error) => return Err(db_error(error)),
        };
        for device in &gone.devices {
            st.devices.shift_remove(device);
            st.media.shift_remove(device);
            for peer in st.sockets.shift_remove(device).unwrap_or_default().values() {
                let _ = peer.send(Outgoing::Close(4003, "account_deleted"));
            }
        }
        let mesh = Mesh::Person(person.to_string());
        if let Some(state) = st.meshes.remove(&mesh)
            && let Some(task) = state.timer_task
        {
            task.abort();
        }
        st.disabled.remove(person);
        st.mailed.forget(&format!("email:{person}"));
        st.mailed.forget(&format!("delete:{person}"));
        for (space, owner, changed) in &gone.shared {
            self.member_removed(st, space, person, changed);
            if let Some(owner) = owner
                && let Ok(Some(member)) = tasks::member_wire(st.store.connection(), space, owner)
            {
                self.send_space(st, space, &json!({"t": "member", "op": "put", "member": member}));
            }
        }
        self.schedule_reminders(st);
        if let Some(data) = self.config.data_dir.clone() {
            let (files, person) = (gone.attachments, person.to_string());
            tokio::task::spawn_blocking(move || {
                for id in files {
                    let _ = std::fs::remove_file(data.join("attachments").join(id));
                }
                crate::http::files::remove_owned(&data.join("files"), &person);
            });
        }
        Ok(true)
    }

    /// The operator blocks a cloud account (or lets it back): its devices' sockets close (4003 `disabled`), and
    /// its devices and tokens do not work while it is blocked. Whether there is such a person.
    pub fn set_disabled(&self, st: &mut State, person: &str, disabled: bool) -> rusqlite::Result<bool> {
        let at = disabled.then(now_ms);
        let changed = st.store.connection().execute(
            "UPDATE users SET disabled_ms = ? WHERE id = ?",
            rusqlite::params![at, person],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        if !disabled {
            st.disabled.remove(person);
            return Ok(true);
        }
        st.disabled.insert(person.to_string());
        let devices: Vec<String> = st
            .devices
            .values()
            .filter(|device| device.user_id == person)
            .map(|device| device.id.clone())
            .collect();
        for device in devices {
            for peer in st.sockets.shift_remove(&device).unwrap_or_default().values() {
                let _ = peer.send(Outgoing::Close(4003, "disabled"));
            }
        }
        Ok(true)
    }

    /// Open sockets closed and first-hub listeners ended, so a restart takes a moment.
    pub fn shutdown(&self) {
        let st = self.lock();
        for peers in st.sockets.values() {
            for peer in peers.values() {
                let _ = peer.send(Outgoing::Close(1001, "restart"));
            }
        }
        for listener in st.legacy.iter().chain(&st.legacy_phones) {
            let _ = listener.queue.try_send(None);
        }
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

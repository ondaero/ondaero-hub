// SPDX-License-Identifier: GPL-3.0-or-later
//! Connected calendars: a person's own accounts (CalDAV, Google, or the address of a feed that is only read), the copy
//! of their events the hub keeps, and changes written through to the provider. The provider's calendar is the truth;
//! nothing is kept here that is not there.
//!
//! The network is never waited for while a database connection is held: each step takes its own.

mod caldav;
pub mod google;
mod ics;
mod store;
mod web;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};
use url::Url;

pub use store::{
    Account, BUSY, Between, Calendar, Kept, accounts, calendars_of, called, event_at, event_of, events_between, reach,
    when, wire,
};
pub use web::{Trouble, Web};

use crate::hub::Hub;
use crate::joining::Window;
use crate::random;
use crate::store::now_ms;
use crate::tasks::{Error, Result, invalid};

pub const TITLE_MAX: usize = 500;
pub const DESCRIPTION_MAX: usize = 8000;
pub const PEOPLE_MAX: usize = 100;
const ACCOUNTS_MAX: usize = 10;

const DAY_MS: i64 = 24 * 3600 * 1000;
/// The stretch of time the hub keeps events of, around now.
const BACK_MS: i64 = 60 * DAY_MS;
const AHEAD_MS: i64 = 400 * DAY_MS;
/// An unchanged calendar is read again once so much of the stretch has moved on.
const SLACK_MS: i64 = 7 * DAY_MS;
const EVERY_MS: i64 = 10 * 60_000;
/// How long a person has to say yes at Google.
const ASKED: Duration = Duration::from_secs(600);

/// An event of a calendar, or one occurrence of a repeating one.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    /// Its place at the provider: an address, a Google id, a feed's UID.
    pub remote: String,
    /// The occurrence: the moment it was first at (CalDAV, feeds), else empty.
    pub instance: String,
    pub etag: String,
    pub title: String,
    pub description: String,
    pub location: String,
    pub all_day: bool,
    /// Whole days run from midnight UTC of the first to midnight UTC after the last, wherever the person is.
    pub start_ms: i64,
    pub end_ms: i64,
    pub time_zone: Option<String>,
    /// `{email, name, status}`.
    pub attendees: Vec<Value>,
    pub organizer: Option<String>,
    /// The person's own, not an invitation to them.
    pub mine: bool,
    pub busy: bool,
    pub recurring: bool,
    /// Marked private or confidential: an assistant learns only that the time is taken (`store::wire`).
    pub private: bool,
}

/// What an event is to be.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub title: String,
    pub description: String,
    pub location: String,
    pub all_day: bool,
    pub start_ms: i64,
    pub end_ms: i64,
    pub time_zone: String,
    pub attendees: Vec<String>,
}

/// A calendar as its provider has it.
#[derive(Clone, Debug)]
pub struct Remote {
    pub remote: String,
    pub name: String,
    pub color: Option<String>,
    pub time_zone: Option<String>,
    pub writable: bool,
}

/// An account as found while connecting.
pub struct Found {
    pub address: String,
    pub emails: Vec<String>,
    /// The provider tells the people of an event.
    pub invites: bool,
    pub calendars: Vec<Remote>,
}

// Secrets and settings

/// Seals what opens an account, under a key that is not in the database.
#[derive(Clone)]
pub struct Safe([u8; 32]);

impl Safe {
    pub fn new(key: [u8; 32]) -> Safe {
        Safe(key)
    }

    /// The key as text (64 hex digits, or base64), else the one in the data folder, made there the first time.
    pub fn of(given: &str, data_dir: &Path) -> std::result::Result<Safe, String> {
        if !given.is_empty() {
            let bytes = hex::decode(given)
                .ok()
                .or_else(|| base64::engine::general_purpose::STANDARD.decode(given).ok());
            let key = bytes.and_then(|bytes| bytes.try_into().ok());
            return key
                .map(Safe)
                .ok_or_else(|| "ONDAERO_HUB_SECRETS_KEY is not 32 bytes in hex or base64".to_string());
        }
        let path = data_dir.join("secrets.key");
        let failed = |error: std::io::Error| format!("{}: {error}", path.display());
        match std::fs::read(&path) {
            Ok(kept) => {
                let key = kept
                    .try_into()
                    .map_err(|_| format!("{} is not a key", path.display()))?;
                Ok(Safe(key))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let key = random::bytes(32);
                crate::identity::write_private(&path, &key).map_err(failed)?;
                Ok(Safe(key.try_into().expect("32 bytes")))
            }
            Err(error) => Err(failed(error)),
        }
    }

    fn key(&self) -> LessSafeKey {
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &self.0).expect("32 bytes"))
    }

    /// `account` is bound in: a secret moved to another account's row does not open.
    fn seal(&self, account: &str, secret: &str) -> String {
        let nonce = random::bytes(12);
        let mut data = secret.as_bytes().to_vec();
        let given = Nonce::try_assume_unique_for_key(&nonce).expect("12 bytes");
        self.key()
            .seal_in_place_append_tag(given, Aad::from(account.as_bytes()), &mut data)
            .expect("a short text");
        URL_SAFE_NO_PAD.encode([nonce, data].concat())
    }

    fn open(&self, account: &str, sealed: &str) -> Option<String> {
        let mut data = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        let nonce = Nonce::try_assume_unique_for_key(data.get(..12)?).ok()?;
        let mut rest = data.split_off(12);
        let opened = self
            .key()
            .open_in_place(nonce, Aad::from(account.as_bytes()), &mut rest)
            .ok()?;
        String::from_utf8(opened.to_vec()).ok()
    }
}

impl std::fmt::Debug for Safe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Safe")
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub safe: Safe,
    /// Servers on the hub's own network, and plain http, may be asked (never by default on a cloud hub).
    pub private: bool,
    pub google: Option<google::App>,
}

/// Connecting tries passwords at servers the caller names: so many an hour.
const CONNECTS_AN_HOUR: usize = 20;

struct Asked {
    person: String,
    verifier: String,
    at: Instant,
}

pub struct Service {
    pub settings: Settings,
    web: Web,
    /// Google's access tokens, by account.
    tokens: Mutex<HashMap<String, (String, Instant)>>,
    asked: Mutex<HashMap<String, Asked>>,
    connects: Mutex<Window>,
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Service {
    pub fn new(settings: Settings) -> Service {
        Service {
            web: Web {
                private: settings.private,
            },
            settings,
            tokens: Mutex::default(),
            asked: Mutex::default(),
            connects: Mutex::new(Window::new(CONNECTS_AN_HOUR, 3600)),
        }
    }
}

/// The stretch of time kept now.
pub fn window() -> (i64, i64) {
    // Whole days, so that it does not differ with every call.
    let now = now_ms() / DAY_MS * DAY_MS;
    (now - BACK_MS, now + AHEAD_MS)
}

/// The name an event made for a request has at the provider: the same request finds it there again.
pub fn uid(calendar: &str, caller: &str, request: &str) -> String {
    let text = format!("{calendar}\n{caller}\n{request}");
    hex::encode(&ring::digest::digest(&ring::digest::SHA256, text.as_bytes()).as_ref()[..16])
}

/// Where an event with this name is in a calendar.
pub fn place(calendar: &Calendar, uid: &str) -> std::result::Result<String, Trouble> {
    if calendar.provider != "caldav" {
        return Ok(uid.to_string());
    }
    let mut home = Url::parse(&calendar.remote).map_err(|_| Trouble::Gone)?;
    if !home.path().ends_with('/') {
        home.set_path(&format!("{}/", home.path()));
    }
    let url = home.join(&format!("{uid}.ics")).map_err(|_| Trouble::Gone)?;
    Ok(url.to_string())
}

// Asking the provider

/// What opens an account now.
enum Key {
    Password(String),
    Token(String),
    Address(Url),
}

async fn key(hub: &Hub, account: &Account) -> std::result::Result<Key, Trouble> {
    let service = &hub.calendar;
    let secret = service
        .settings
        .safe
        .open(&account.id, &account.secret)
        .ok_or(Trouble::SignIn)?;
    match account.provider.as_str() {
        "caldav" => Ok(Key::Password(secret)),
        "ics" => Ok(Key::Address(service.web.address(&secret)?)),
        _ => {
            let kept = held(&service.tokens).get(&account.id).cloned();
            if let Some((token, until)) = kept
                && until > Instant::now()
            {
                return Ok(Key::Token(token));
            }
            let app = service.settings.google.as_ref().ok_or(Trouble::SignIn)?;
            let token = app.access(&service.web, &secret).await?;
            held(&service.tokens).insert(account.id.clone(), token.clone());
            Ok(Key::Token(token.0))
        }
    }
}

/// The account's provider, opened.
struct Provider<'a> {
    hub: &'a Hub,
    account: &'a Account,
    key: Key,
}

impl Provider<'_> {
    fn web(&self) -> &Web {
        &self.hub.calendar.web
    }

    fn dav<'a>(&'a self, password: &'a str) -> caldav::Dav<'a> {
        caldav::Dav {
            web: self.web(),
            username: &self.account.username,
            password,
        }
    }

    fn google<'a>(&'a self, token: &'a str) -> google::Google<'a> {
        let app = self.hub.calendar.settings.google.as_ref();
        google::Google {
            web: self.web(),
            api: app.map_or("", |app| app.api.as_str()),
            token,
        }
    }

    fn url(text: &str) -> std::result::Result<Url, Trouble> {
        Url::parse(text).map_err(|_| Trouble::Gone)
    }

    /// The calendars there are now; `None` where that is not asked (a feed is one calendar).
    async fn calendars(&self) -> std::result::Result<Option<(Vec<Remote>, bool)>, Trouble> {
        match &self.key {
            Key::Address(_) => Ok(None),
            Key::Password(password) => {
                let home = Self::url(&self.account.address)?;
                Ok(Some(self.dav(password).calendars(&home).await?))
            }
            Key::Token(token) => {
                let found = self.google(token).calendars().await?;
                Ok(Some((found.calendars, found.invites)))
            }
        }
    }

    /// A calendar's events and its mark; `None` if it is as `mark` says.
    async fn pull(
        &self,
        calendar: &Calendar,
        zone: &str,
        window: (i64, i64),
        mark: &str,
    ) -> std::result::Result<Option<(Vec<Event>, String)>, Trouble> {
        let zone = calendar.time_zone.as_deref().unwrap_or(zone);
        match &self.key {
            Key::Token(token) => self.google(token).pull(&calendar.remote, zone, window, mark).await,
            Key::Password(password) => {
                let dav = self.dav(password);
                let url = Self::url(&calendar.remote)?;
                let now = dav.mark(&url).await?;
                if !now.is_empty() && now == mark {
                    return Ok(None);
                }
                let events = dav.pull(&url, &self.account.emails, zone, window).await?;
                Ok(Some((events, now)))
            }
            Key::Address(url) => {
                let answer = self.web().send("GET", url, &[("Accept", "text/calendar")], Vec::new());
                let answer = answer.await?.done()?;
                let now = hex::encode(ring::digest::digest(&ring::digest::SHA256, &answer.body));
                if now == mark {
                    return Ok(None);
                }
                let events = ics::events(&answer.text(), "", "", &[], zone, window)
                    .map_err(|_| Trouble::Strange("there is no calendar at this address"))?;
                Ok(Some((events, now)))
            }
        }
    }
}

/// A change of one event at its provider. `invite`: the people of the event are told.
pub enum Write<'a> {
    Create { uid: &'a str, draft: &'a Draft },
    Update { event: &'a Event, draft: &'a Draft },
    Delete { event: &'a Event },
}

impl Provider<'_> {
    async fn write(&self, calendar: &Calendar, write: &Write<'_>, invite: bool) -> std::result::Result<(), Trouble> {
        let me = self.account.emails.first().map(String::as_str);
        let strange = Trouble::Strange("the event cannot be written as it is in the calendar");
        match &self.key {
            Key::Address(_) => Err(Trouble::Denied),
            Key::Token(token) => {
                let (google, id) = (self.google(token), &calendar.remote);
                match write {
                    Write::Create { uid, draft } => google.create(id, uid, draft, invite).await,
                    Write::Update { event, draft } => google.update(id, event, draft, invite).await,
                    Write::Delete { event } => google.delete(id, event, invite).await,
                }
            }
            Key::Password(password) => {
                let dav = self.dav(password);
                if let Write::Create { uid, draft } = write {
                    let url = Self::url(&place(calendar, uid)?)?;
                    let text = ics::created(uid, draft, me, invite).ok_or(strange)?;
                    return dav.put(&url, &text, None).await;
                }
                let (Write::Update { event, .. } | Write::Delete { event }) = write else {
                    return Err(strange);
                };
                let url = Self::url(&event.remote)?;
                let instance = match event.instance.as_str() {
                    "" => None,
                    at => Some(at.parse::<i64>().map_err(|_| strange.clone())?),
                };
                let (text, etag) = dav.get(&url).await?;
                if !etag.is_empty() && !event.etag.is_empty() && etag != event.etag {
                    return Err(Trouble::Changed);
                }
                let etag = if etag.is_empty() { &event.etag } else { &etag };
                match (write, instance) {
                    (Write::Update { draft, .. }, _) => {
                        let text = ics::updated(&text, instance, draft, me, invite).ok_or(strange)?;
                        dav.put(&url, &text, Some(etag)).await?;
                    }
                    (_, Some(at)) => {
                        let text = ics::without(&text, at).ok_or(strange)?;
                        dav.put(&url, &text, Some(etag)).await?;
                    }
                    _ => dav.delete(&url, etag).await?,
                }
                Ok(())
            }
        }
    }
}

// Syncing

async fn opened<'a>(hub: &'a Hub, account: &'a Account) -> std::result::Result<Provider<'a>, Trouble> {
    Ok(Provider {
        hub,
        account,
        key: key(hub, account).await?,
    })
}

/// Reads a calendar into the database, if it changed. Whether its events differ from those kept.
async fn refresh(hub: &Hub, provider: &Provider<'_>, calendar: &Calendar, zone: &str, again: bool) -> Result<bool> {
    let window = window();
    let moved = window.1 - calendar.to_ms > SLACK_MS;
    let mark = if moved || again { "" } else { calendar.mark.as_str() };
    let Some((events, mark)) = provider.pull(calendar, zone, window, mark).await? else {
        return Ok(false);
    };
    let mut db = hub.db().await?;
    store::replace_events(&mut db, &calendar.id, &events, &mark, window).await
}

/// Reads one account anew: which calendars it has, and the events of those that are shown. `again`: also those that
/// say they did not change.
pub async fn sync(hub: &Hub, id: &str, again: bool) -> Result<()> {
    let _turn = hub.turn(&format!("calendar:{id}")).await;
    let (account, zone) = {
        let mut db = hub.db().await?;
        let Some(account) = store::account(&mut db, id).await? else {
            return Ok(());
        };
        let clock = crate::tasks::clock_of(&mut db, &hub.config.clock, &account.user_id).await?;
        (account, clock.name)
    };
    let (changed, outcome) = sync_held(hub, &account, &zone, again).await;
    let trouble = match outcome {
        Ok(()) => None,
        Err(Error::Calendar(trouble)) => Some(trouble),
        Err(error) => return Err(error),
    };
    if trouble == Some(Trouble::SignIn) {
        held(&hub.calendar.tokens).remove(id);
    }
    let state = match &trouble {
        None => "ok",
        Some(Trouble::SignIn) => "sign_in",
        Some(_) => "failing",
    };
    let mut db = hub.db().await?;
    let wait = if trouble.is_none() {
        EVERY_MS
    } else {
        // Ten minutes, twenty, … up to a day.
        (EVERY_MS << account.failures.clamp(0, 8)).min(DAY_MS)
    };
    store::synced(&mut db, &account, state, wait).await?;
    if changed || state != account.state {
        tell(hub, &account.user_id);
    }
    trouble.map_or(Ok(()), |trouble| Err(trouble.into()))
}

/// Whether anything changed (also if it then failed), and how it went.
async fn sync_held(hub: &Hub, account: &Account, zone: &str, again: bool) -> (bool, Result<()>) {
    let mut changed = false;
    let work = async {
        let provider = opened(hub, account).await?;
        if let Some((found, invites)) = provider.calendars().await? {
            let mut db = hub.db().await?;
            changed |= store::put_calendars(&mut db, account, &found, invites).await?;
        }
        let calendars = store::calendars_in(&mut hub.db().await?, &account.id).await?;
        let mut trouble = None;
        for calendar in calendars.iter().filter(|calendar| calendar.shown) {
            match refresh(hub, &provider, calendar, zone, again).await {
                Ok(new) => changed |= new,
                // One calendar that fails does not keep the others from being read.
                Err(Error::Calendar(Trouble::SignIn)) => return Err(Trouble::SignIn.into()),
                Err(Error::Calendar(why)) => trouble = Some(why),
                Err(error) => return Err(error),
            }
        }
        trouble.map_or(Ok(()), |trouble| Err(trouble.into()))
    };
    let outcome = work.await;
    (changed, outcome)
}

/// The person's devices read their calendars anew.
pub fn tell(hub: &Hub, person: &str) {
    hub.send_users(&hub.lock(), &[person.to_string()], &json!({"t": "calendar_changed"}));
}

/// Keeps every account up to date, for as long as the hub runs.
pub async fn keep(hub: Arc<Hub>) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let due = async { store::due(&mut hub.db().await?).await }.await;
        for id in due.unwrap_or_default() {
            if hub.stopping() {
                return;
            }
            if let Err(Error::Db(error)) = sync(&hub, &id, false).await {
                tracing::error!("calendars: {error}");
            }
        }
    }
}

/// Writes one change through, then reads the calendar again. That it could not be read again afterwards does not undo
/// what was written (the next sync shows it).
pub async fn write(hub: &Hub, calendar: &Calendar, write: Write<'_>, invite: bool) -> Result<()> {
    let _turn = hub.turn(&format!("calendar:{}", calendar.account_id)).await;
    let (account, zone) = {
        let mut db = hub.db().await?;
        let account = store::account(&mut db, &calendar.account_id).await?;
        let account = account.ok_or(Error::NotFound("calendar"))?;
        let clock = crate::tasks::clock_of(&mut db, &hub.config.clock, &account.user_id).await?;
        (account, clock.name)
    };
    let provider = opened(hub, &account).await?;
    let done = provider.write(calendar, &write, invite).await;
    if matches!(done, Ok(_) | Err(Trouble::Changed | Trouble::Gone)) {
        match refresh(hub, &provider, calendar, &zone, true).await {
            Ok(true) => tell(hub, &account.user_id),
            Ok(false) => {}
            Err(Error::Db(error)) => tracing::error!("calendars: {error}"),
            Err(_) => {}
        }
    }
    Ok(done?)
}

// Accounts

fn may_connect(hub: &Hub, person: &str) -> Result<()> {
    if held(&hub.calendar.connects).take(person) {
        Ok(())
    } else {
        Err(invalid("account", "too many tries: wait an hour"))
    }
}

async fn add(
    hub: &Hub,
    person: &str,
    provider: &str,
    name: &str,
    username: &str,
    secret: &str,
    found: Found,
) -> Result<String> {
    let id = {
        let mut db = hub.db().await?;
        let known = store::known(&mut db, person, provider, &found.address, username).await?;
        if known.is_none() && accounts(&mut db, person).await?.len() >= ACCOUNTS_MAX {
            return Err(invalid("account", format!("at most {ACCOUNTS_MAX} accounts")));
        }
        let account = Account {
            id: known.clone().unwrap_or_else(random::id),
            user_id: person.into(),
            provider: provider.into(),
            name: name.into(),
            address: found.address.clone(),
            username: username.into(),
            emails: found.emails.clone(),
            invites: found.invites,
            ..Account::default()
        };
        let sealed = hub.calendar.settings.safe.seal(&account.id, secret);
        store::put_account(
            &mut db,
            &Account {
                secret: sealed,
                ..account.clone()
            },
            known.is_some(),
        )
        .await?;
        store::put_calendars(&mut db, &account, &found.calendars, found.invites).await?;
        held(&hub.calendar.tokens).remove(&account.id);
        account.id
    };
    // The calendars are there; that their events could not be read yet shows in the account's state.
    match sync(hub, &id, true).await {
        Err(error @ Error::Db(_)) => Err(error),
        _ => Ok(id),
    }
}

/// Connects a CalDAV account (with an app password), or signs it in again.
pub async fn connect_caldav(hub: &Hub, person: &str, address: &str, username: &str, password: &str) -> Result<String> {
    may_connect(hub, person)?;
    let web = &hub.calendar.web;
    let url = web
        .address(address)
        .map_err(|trouble| invalid("address", trouble.text()))?;
    let dav = caldav::Dav {
        web,
        username,
        password,
    };
    let found = dav.connect(&url).await.map_err(|trouble| match trouble {
        Trouble::Address(why) | Trouble::Strange(why) => invalid("address", why),
        Trouble::SignIn => invalid("password", "the server does not take this name and password"),
        trouble => trouble.into(),
    })?;
    let name = url.host_str().unwrap_or("CalDAV").to_string();
    add(hub, person, "caldav", &name, username, password, found).await
}

/// Connects a feed (`.ics`, `webcal://`), which is only read. Its address may be what keeps it secret: it is kept as
/// a password is, and only its host is shown.
pub async fn connect_feed(hub: &Hub, person: &str, address: &str) -> Result<String> {
    may_connect(hub, person)?;
    let web = &hub.calendar.web;
    let wrong = |trouble: Trouble| match trouble {
        Trouble::Away => trouble.into(),
        trouble => invalid("address", trouble.text()),
    };
    let url = web.address(address).map_err(wrong)?;
    let answer = web.send("GET", &url, &[("Accept", "text/calendar")], Vec::new()).await;
    let answer = answer.and_then(web::Answer::done).map_err(wrong)?;
    let name = ics::name_of(&answer.text()).map_err(|_| invalid("address", "there is no calendar at this address"))?;
    let host = url.host_str().unwrap_or_default().to_string();
    let name = if name.is_empty() { host.clone() } else { name };
    let mark = hex::encode(&ring::digest::digest(&ring::digest::SHA256, url.as_str().as_bytes()).as_ref()[..6]);
    let found = Found {
        address: host,
        emails: Vec::new(),
        invites: false,
        calendars: vec![Remote {
            remote: "feed".into(),
            name: name.clone(),
            color: None,
            time_zone: None,
            writable: false,
        }],
    };
    add(hub, person, "ics", &name, &mark, url.as_str(), found).await
}

/// The address at Google where the person says yes.
pub fn ask_google(hub: &Hub, person: &str) -> Result<String> {
    let service = &hub.calendar;
    let Some(app) = &service.settings.google else {
        return Err(invalid(
            "provider",
            "this hub has no Google sign-in: connect Google by the calendar's secret iCal address",
        ));
    };
    may_connect(hub, person)?;
    let (state, verifier) = (random::token_urlsafe(24), random::token_urlsafe(48));
    let challenge = URL_SAFE_NO_PAD.encode(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()));
    let mut asked = held(&service.asked);
    asked.retain(|_, asked| asked.at.elapsed() < ASKED);
    let address = app.ask(&state, &challenge);
    let new = Asked {
        person: person.into(),
        verifier,
        at: Instant::now(),
    };
    asked.insert(state, new);
    Ok(address)
}

/// What the person came back with. `state` must be one this very person was sent with: else someone could have their
/// own account connected to another person.
pub async fn finish_google(hub: &Hub, person: &str, state: &str, code: &str) -> Result<String> {
    let service = &hub.calendar;
    let app = service.settings.google.as_ref().ok_or(Error::NotFound("provider"))?;
    let asked = {
        let mut all = held(&service.asked);
        let fits = all
            .get(state)
            .is_some_and(|asked| asked.person == person && asked.at.elapsed() < ASKED);
        fits.then(|| all.remove(state)).flatten()
    };
    let asked = asked.ok_or_else(|| invalid("state", "this sign-in is over: start again"))?;
    let refused = |trouble: Trouble| match trouble {
        Trouble::Away => trouble.into(),
        trouble => invalid("code", trouble.text()),
    };
    let refresh = app.redeem(&service.web, code, &asked.verifier).await.map_err(refused)?;
    let (token, _) = app.access(&service.web, &refresh).await.map_err(refused)?;
    let google = google::Google {
        web: &service.web,
        api: &app.api,
        token: &token,
    };
    let found = google.calendars().await?;
    let name = found.address.clone();
    add(hub, person, "google", &name, &name, &refresh, found).await
}

/// Forgets an account and the copy of its events; the provider's calendars stay as they are.
pub async fn disconnect(hub: &Hub, person: &str, id: &str) -> Result<()> {
    let _turn = hub.turn(&format!("calendar:{id}")).await;
    let mut db = hub.db().await?;
    store::owned(&mut db, person, id).await?;
    db.execute("DELETE FROM calendar_accounts WHERE id = ?", [id]).await?;
    drop(db);
    held(&hub.calendar.tokens).remove(id);
    tell(hub, person);
    Ok(())
}

/// What the person chooses of a calendar: whether Ondaero shows (and keeps) it, what their assistants may do in it.
pub async fn choose(hub: &Hub, person: &str, id: &str, shown: Option<bool>, agents: Option<&str>) -> Result<()> {
    let account = {
        let mut db = hub.db().await?;
        store::choose(&mut db, person, id, shown, agents).await?
    };
    if shown == Some(true) {
        match sync(hub, &account, false).await {
            Err(error @ Error::Db(_)) => return Err(error),
            _ => return Ok(()),
        }
    }
    tell(hub, person);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_opens_only_for_its_account() {
        let safe = Safe::new([7; 32]);
        let sealed = safe.seal("a", "app password");
        assert!(!sealed.contains("app"));
        assert_eq!(safe.open("a", &sealed).as_deref(), Some("app password"));
        assert_eq!(safe.open("b", &sealed), None);
        assert_eq!(Safe::new([8; 32]).open("a", &sealed), None);
        assert_ne!(sealed, safe.seal("a", "app password"));
    }

    #[test]
    fn the_key_is_made_once() {
        let dir = tempfile::tempdir().unwrap();
        let sealed = Safe::of("", dir.path()).unwrap().seal("a", "x");
        assert!(Safe::of("", dir.path()).unwrap().open("a", &sealed).is_some());
        assert!(Safe::of("short", dir.path()).is_err());
        assert!(
            Safe::of(&"ab".repeat(32), dir.path())
                .unwrap()
                .open("a", &sealed)
                .is_none()
        );
    }
}

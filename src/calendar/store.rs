// SPDX-License-Identifier: GPL-3.0-or-later
//! The calendars in the database. Every question of an integration goes by its own eyes: it sees a calendar only if
//! the person opened calendars to it and did not close this one. Of a private event it learns only that the time is taken.

use std::collections::HashMap;

use jiff::Timestamp;
use serde_json::{Value, json};

use super::{Event, Remote};
use crate::agents;
use crate::db::{Db, OptionalExtension, Row};
use crate::params;
use crate::random;
use crate::store::now_ms;
use crate::tasks::{self, Actor, Clock, Error, Result};

#[derive(Clone, Debug, Default)]
pub struct Account {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub name: String,
    pub address: String,
    pub username: String,
    /// Sealed (`Safe`).
    pub secret: String,
    /// The person's own addresses there.
    pub emails: Vec<String>,
    pub invites: bool,
    pub state: String,
    pub synced_ms: Option<i64>,
    pub failures: i64,
}

#[derive(Clone, Debug)]
pub struct Calendar {
    pub id: String,
    pub account_id: String,
    pub remote: String,
    pub name: String,
    pub color: Option<String>,
    pub time_zone: Option<String>,
    pub writable: bool,
    pub shown: bool,
    pub agents: String,
    pub mark: String,
    pub to_ms: i64,
    pub provider: String,
    pub invites: bool,
    pub synced_ms: Option<i64>,
    pub state: String,
    /// The caller sees what private events are about: the person does, an integration does not (`calendars_of`).
    pub whole: bool,
}

/// What an integration reads for the title of a private event.
pub const BUSY: &str = "Busy";

/// An event as kept.
#[derive(Clone, Debug)]
pub struct Kept {
    pub id: String,
    pub calendar_id: String,
    pub version: i64,
    pub event: Event,
}

const ACCOUNT: &str = "SELECT id, user_id, provider, name, address, username, secret, emails, invites, state, \
     synced_ms, failures FROM calendar_accounts";

fn account_of(row: &Row) -> crate::db::Result<Account> {
    Ok(Account {
        id: row.get(0)?,
        user_id: row.get(1)?,
        provider: row.get(2)?,
        name: row.get(3)?,
        address: row.get(4)?,
        username: row.get(5)?,
        secret: row.get(6)?,
        emails: serde_json::from_str(&row.get::<_, String>(7)?).unwrap_or_default(),
        invites: row.get::<_, i64>(8)? != 0,
        state: row.get(9)?,
        synced_ms: row.get(10)?,
        failures: row.get(11)?,
    })
}

pub async fn account(db: &mut Db, id: &str) -> Result<Option<Account>> {
    Ok(db
        .query_row(&format!("{ACCOUNT} WHERE id = ?"), [id], account_of)
        .await
        .optional()?)
}

pub async fn accounts(db: &mut Db, person: &str) -> Result<Vec<Account>> {
    let query = format!("{ACCOUNT} WHERE user_id = ? ORDER BY created_ms, id");
    Ok(db.query_map(&query, [person], account_of).await?)
}

pub async fn owned(db: &mut Db, person: &str, id: &str) -> Result<()> {
    match account(db, id).await? {
        Some(account) if account.user_id == person => Ok(()),
        _ => Err(Error::NotFound("calendar account")),
    }
}

/// The account of this name the person already connected: it is signed in again, not twice.
pub async fn known(db: &mut Db, person: &str, provider: &str, address: &str, username: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM calendar_accounts WHERE user_id = ? AND provider = ? AND address = ? AND username = ?",
            [person, provider, address, username],
            |row| row.get(0),
        )
        .await
        .optional()?)
}

pub async fn put_account(db: &mut Db, account: &Account, known: bool) -> Result<()> {
    let emails = serde_json::to_string(&account.emails).unwrap_or_default();
    if known {
        db.execute(
            "UPDATE calendar_accounts SET secret = ?, emails = ?, invites = ?, state = 'ok', failures = 0 WHERE id = ?",
            params![account.secret, emails, i64::from(account.invites), account.id],
        )
        .await?;
        return Ok(());
    }
    db.execute(
        "INSERT INTO calendar_accounts (id, user_id, provider, name, address, username, secret, emails, invites, \
         created_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            account.id,
            account.user_id,
            account.provider,
            account.name,
            account.address,
            account.username,
            account.secret,
            emails,
            i64::from(account.invites),
            now_ms()
        ],
    )
    .await?;
    Ok(())
}

pub async fn synced(db: &mut Db, account: &Account, state: &str, wait: i64) -> Result<()> {
    let now = now_ms();
    let fine = state == "ok";
    db.execute(
        "UPDATE calendar_accounts SET state = ?, next_ms = ?, failures = ?, synced_ms = ? WHERE id = ?",
        params![
            state,
            now + wait,
            if fine { 0 } else { account.failures + 1 },
            if fine { Some(now) } else { account.synced_ms },
            account.id
        ],
    )
    .await?;
    Ok(())
}

/// The accounts to be read now. One whose sign-in is refused waits for the person.
pub async fn due(db: &mut Db) -> Result<Vec<String>> {
    Ok(db
        .query_map(
            "SELECT a.id FROM calendar_accounts a JOIN users u ON u.id = a.user_id WHERE a.next_ms <= ? \
             AND a.state <> 'sign_in' AND u.disabled_ms IS NULL ORDER BY a.next_ms LIMIT 50",
            [now_ms()],
            |row| row.get(0),
        )
        .await?)
}

// Calendars

const CALENDAR: &str = "SELECT c.id, c.account_id, c.remote, c.name, c.color, c.time_zone, c.writable, c.shown, \
     c.agents, c.mark, c.to_ms, a.provider, a.invites, a.synced_ms, a.state \
     FROM calendars c JOIN calendar_accounts a ON a.id = c.account_id";

fn calendar_of(row: &Row) -> crate::db::Result<Calendar> {
    Ok(Calendar {
        id: row.get(0)?,
        account_id: row.get(1)?,
        remote: row.get(2)?,
        name: row.get(3)?,
        color: row.get(4)?,
        time_zone: row.get(5)?,
        writable: row.get::<_, i64>(6)? != 0,
        shown: row.get::<_, i64>(7)? != 0,
        agents: row.get(8)?,
        mark: row.get(9)?,
        to_ms: row.get(10)?,
        provider: row.get(11)?,
        invites: row.get::<_, i64>(12)? != 0,
        synced_ms: row.get(13)?,
        state: row.get(14)?,
        whole: true,
    })
}

pub async fn calendars_in(db: &mut Db, account: &str) -> Result<Vec<Calendar>> {
    let query = format!("{CALENDAR} WHERE c.account_id = ? ORDER BY c.name, c.id");
    Ok(db.query_map(&query, [account], calendar_of).await?)
}

/// The account's calendars as the provider has them now. Whether anything changed.
pub async fn put_calendars(db: &mut Db, account: &Account, found: &[Remote], invites: bool) -> Result<bool> {
    let mut tx = db.begin().await?;
    if invites != account.invites {
        tx.execute(
            "UPDATE calendar_accounts SET invites = ? WHERE id = ?",
            params![i64::from(invites), account.id],
        )
        .await?;
    }
    let kept = calendars_in(&mut tx, &account.id).await?;
    let mut changed = false;
    for new in found {
        let known = kept.iter().find(|calendar| calendar.remote == new.remote);
        let name = crate::py::clean(&new.name, 200);
        let name = if name.is_empty() { "Calendar".to_string() } else { name };
        // `#RRGGBB`; Apple adds an opacity.
        let color = new.color.as_deref().map(str::trim).and_then(|color| color.get(..7));
        let color = color
            .filter(|color| color.starts_with('#') && color.bytes().skip(1).all(|digit| digit.is_ascii_hexdigit()));
        let zone = new.time_zone.as_deref().filter(|zone| tasks::valid_time_zone(zone));
        match known {
            Some(kept)
                if kept.name == name
                    && kept.color.as_deref() == color
                    && kept.time_zone.as_deref() == zone
                    && kept.writable == new.writable => {}
            Some(kept) => {
                changed = true;
                tx.execute(
                    "UPDATE calendars SET name = ?, color = ?, time_zone = ?, writable = ? WHERE id = ?",
                    params![name, color, zone, i64::from(new.writable), kept.id],
                )
                .await?;
            }
            None => {
                changed = true;
                tx.execute(
                    "INSERT INTO calendars (id, account_id, user_id, remote, name, color, time_zone, writable) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        random::id(),
                        account.id,
                        account.user_id,
                        new.remote,
                        name,
                        color,
                        zone,
                        i64::from(new.writable)
                    ],
                )
                .await?;
            }
        }
    }
    for gone in kept
        .iter()
        .filter(|kept| !found.iter().any(|new| new.remote == kept.remote))
    {
        changed = true;
        tx.execute("DELETE FROM calendars WHERE id = ?", [&gone.id]).await?;
    }
    tx.commit().await?;
    Ok(changed)
}

/// Sets what the person chose; gives the account.
pub async fn choose(db: &mut Db, person: &str, id: &str, shown: Option<bool>, agents: Option<&str>) -> Result<String> {
    let mut tx = db.begin().await?;
    let account: Option<String> = tx
        .query_row(
            "SELECT account_id FROM calendars WHERE id = ? AND user_id = ?",
            [id, person],
            |row| row.get(0),
        )
        .await
        .optional()?;
    let account = account.ok_or(Error::NotFound("calendar"))?;
    if let Some(agents) = agents {
        tx.execute("UPDATE calendars SET agents = ? WHERE id = ?", [agents, id])
            .await?;
    }
    if let Some(shown) = shown {
        tx.execute(
            "UPDATE calendars SET shown = ?, mark = '' WHERE id = ?",
            params![i64::from(shown), id],
        )
        .await?;
        if !shown {
            // What the person does not want to see is not kept either.
            tx.execute("DELETE FROM calendar_events WHERE calendar_id = ?", [id])
                .await?;
        }
    }
    tx.commit().await?;
    Ok(account)
}

/// What a caller may do with calendars at all: `(read, write)`. A person at their own app may all.
pub async fn reach(db: &mut Db, actor: &Actor) -> Result<(bool, bool)> {
    let Some(id) = agents::id_of(actor) else {
        return Ok((true, actor.write));
    };
    let given: Option<String> = db
        .query_row(
            "SELECT calendar FROM integrations WHERE id = ? AND user_id = ? AND revoked_ms IS NULL",
            [id, &actor.user_id],
            |row| row.get(0),
        )
        .await
        .optional()?;
    Ok(match given.as_deref() {
        Some("write") => (true, actor.write),
        Some("read") => (true, false),
        _ => (false, false),
    })
}

/// The calendars the caller sees: all of them for the person, for an integration those shown and not kept from it.
pub async fn calendars_of(db: &mut Db, actor: &Actor) -> Result<Vec<Calendar>> {
    let (read, write) = reach(db, actor).await?;
    if !read {
        return Err(Error::Forbidden(
            "the person has not opened their calendars to this connection: Ondaero, Settings, Integrations".into(),
        ));
    }
    let agent = agents::id_of(actor).is_some();
    let only = if agent {
        "AND c.shown = 1 AND c.agents <> 'off'"
    } else {
        ""
    };
    let query = format!("{CALENDAR} WHERE c.user_id = ? {only} ORDER BY a.created_ms, a.id, c.name, c.id");
    let mut found = db.query_map(&query, [&actor.user_id], calendar_of).await?;
    for calendar in &mut found {
        calendar.writable &= write && (!agent || calendar.agents == "write");
        calendar.whole = !agent;
    }
    Ok(found)
}

// Events

const EVENT: &str = "SELECT e.id, e.calendar_id, e.version, e.remote, e.instance, e.etag, e.title, e.description, \
     e.location, e.all_day, e.start_ms, e.end_ms, e.time_zone, e.attendees, e.organizer, e.mine, e.busy, e.recurring, \
     e.private \
     FROM calendar_events e";

fn event_row(row: &Row) -> crate::db::Result<Kept> {
    Ok(Kept {
        id: row.get(0)?,
        calendar_id: row.get(1)?,
        version: row.get(2)?,
        event: Event {
            remote: row.get(3)?,
            instance: row.get(4)?,
            etag: row.get(5)?,
            title: row.get(6)?,
            description: row.get(7)?,
            location: row.get(8)?,
            all_day: row.get::<_, i64>(9)? != 0,
            start_ms: row.get(10)?,
            end_ms: row.get(11)?,
            time_zone: row.get(12)?,
            attendees: serde_json::from_str(&row.get::<_, String>(13)?).unwrap_or_default(),
            organizer: row.get(14)?,
            mine: row.get::<_, i64>(15)? != 0,
            busy: row.get::<_, i64>(16)? != 0,
            recurring: row.get::<_, i64>(17)? != 0,
            private: row.get::<_, i64>(18)? != 0,
        },
    })
}

/// Puts what was read in the place of what was kept; an event that stays keeps its id. Whether anything differs.
pub async fn replace_events(
    db: &mut Db,
    calendar: &str,
    events: &[Event],
    mark: &str,
    window: (i64, i64),
) -> Result<bool> {
    let mut tx = db.begin().await?;
    let shown: Option<i64> = tx
        .query_row("SELECT shown FROM calendars WHERE id = ?", [calendar], |row| row.get(0))
        .await
        .optional()?;
    if shown != Some(1) {
        // Hidden or disconnected while it was read.
        return Ok(false);
    }
    let mut kept: HashMap<(String, String), Kept> = tx
        .query_map(&format!("{EVENT} WHERE e.calendar_id = ?"), [calendar], event_row)
        .await?
        .into_iter()
        .map(|kept| ((kept.event.remote.clone(), kept.event.instance.clone()), kept))
        .collect();
    let mut changed = false;
    let mut seen = std::collections::HashSet::new();
    for event in events {
        let key = (event.remote.clone(), event.instance.clone());
        if !seen.insert(key.clone()) || event.start_ms > event.end_ms {
            continue;
        }
        let old = kept.remove(&key);
        if old.as_ref().is_some_and(|old| old.event == *event) {
            continue;
        }
        // Another ETag alone (an occurrence beside it changed) is nothing to tell of, but a version of its own.
        changed = true;
        let people = serde_json::to_string(&event.attendees).unwrap_or_default();
        tx.execute(
            "INSERT INTO calendar_events (id, calendar_id, remote, instance, etag, title, description, location, \
             all_day, start_ms, end_ms, time_zone, attendees, organizer, mine, busy, recurring, private, version) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(calendar_id, remote, instance) DO UPDATE SET etag = excluded.etag, title = excluded.title, \
             description = excluded.description, location = excluded.location, all_day = excluded.all_day, \
             start_ms = excluded.start_ms, end_ms = excluded.end_ms, time_zone = excluded.time_zone, \
             attendees = excluded.attendees, organizer = excluded.organizer, mine = excluded.mine, \
             busy = excluded.busy, recurring = excluded.recurring, private = excluded.private, \
             version = excluded.version",
            params![
                old.as_ref().map_or_else(random::id, |old| old.id.clone()),
                calendar,
                event.remote,
                event.instance,
                event.etag,
                event.title,
                event.description,
                event.location,
                i64::from(event.all_day),
                event.start_ms,
                event.end_ms,
                event.time_zone,
                people,
                event.organizer,
                i64::from(event.mine),
                i64::from(event.busy),
                i64::from(event.recurring),
                i64::from(event.private),
                old.map_or(1, |old| old.version + 1)
            ],
        )
        .await?;
    }
    for gone in kept.values() {
        changed = true;
        tx.execute("DELETE FROM calendar_events WHERE id = ?", [&gone.id])
            .await?;
    }
    tx.execute(
        "UPDATE calendars SET mark = ?, from_ms = ?, to_ms = ? WHERE id = ?",
        params![mark, window.0, window.1, calendar],
    )
    .await?;
    tx.commit().await?;
    Ok(changed)
}

/// Events that touch a stretch of time, in order. `when`: the stretch in moments, for those with a time; `days`: the
/// same stretch as whole days (midnights UTC), for those without. Both ends: from, and before. One that only ends when
/// the stretch starts is not in it.
pub struct Between<'a> {
    pub calendars: &'a [String],
    /// `Calendar::whole`. Without it a private event is not found by its text, and one that takes no time not at all.
    pub whole: bool,
    pub when: (i64, i64),
    pub days: (i64, i64),
    pub query: Option<&'a str>,
    pub after: Option<(i64, String)>,
    pub limit: usize,
}

pub async fn events_between(db: &mut Db, asked: &Between<'_>) -> Result<Vec<Kept>> {
    if asked.calendars.is_empty() {
        return Ok(Vec::new());
    }
    let places = vec!["?"; asked.calendars.len()].join(", ");
    let mut values = params![asked.when.1, asked.when.0, asked.when.0, asked.days.1, asked.days.0];
    values.extend(asked.calendars.iter().flat_map(|id| params![id]));
    let mut query = format!(
        "{EVENT} WHERE ((e.all_day = 0 AND e.start_ms < ? AND (e.end_ms > ? OR e.start_ms >= ?)) \
         OR (e.all_day = 1 AND e.start_ms < ? AND e.end_ms > ?)) AND e.calendar_id IN ({places})"
    );
    if !asked.whole {
        let hidden = if asked.query.is_some() {
            " AND e.private = 0"
        } else {
            " AND (e.private = 0 OR e.busy = 1)"
        };
        query.push_str(hidden);
    }
    if let Some((start, id)) = &asked.after {
        query.push_str(" AND (e.start_ms > ? OR (e.start_ms = ? AND e.id > ?))");
        values.extend(params![start, start, id]);
    }
    query.push_str(" ORDER BY e.start_ms, e.id");
    let Some(text) = asked.query.map(str::to_lowercase) else {
        query.push_str(&format!(" LIMIT {}", asked.limit));
        return Ok(db.query_map(&query, values, event_row).await?);
    };
    // Letter case aside, also beyond ASCII, which SQLite's own LIKE does not know.
    let found = db.query_map(&query, values, event_row).await?;
    Ok(found
        .into_iter()
        .filter(|kept| {
            [&kept.event.title, &kept.event.description, &kept.event.location]
                .iter()
                .any(|field| field.to_lowercase().contains(&text))
        })
        .take(asked.limit)
        .collect())
}

/// An event in one of the calendars the caller sees.
pub async fn event_of(db: &mut Db, calendars: &[Calendar], id: &str) -> Result<Kept> {
    let found = db
        .query_row(&format!("{EVENT} WHERE e.id = ?"), [id], event_row)
        .await
        .optional()?;
    found
        .filter(|kept| {
            calendars.iter().any(|calendar| {
                calendar.id == kept.calendar_id && (calendar.whole || !kept.event.private || kept.event.busy)
            })
        })
        .ok_or(Error::NotFound("event"))
}

/// The event at this place of a calendar (after it was written).
pub async fn event_at(db: &mut Db, calendar: &str, remote: &str, instance: &str) -> Result<Option<Kept>> {
    let query = format!("{EVENT} WHERE e.calendar_id = ? AND e.remote = ? AND e.instance = ?");
    Ok(db
        .query_row(&query, [calendar, remote, instance], event_row)
        .await
        .optional()?)
}

/// A moment on the clock's wall, with its offset.
pub fn shown(ms: i64, clock: &Clock) -> Value {
    let at = Timestamp::from_millisecond(ms).ok();
    let zone = jiff::tz::TimeZone::get(&clock.name).unwrap_or(jiff::tz::TimeZone::UTC);
    at.map_or(Value::Null, |at| {
        json!(at.to_zoned_datetime(zone).strftime("%Y-%m-%dT%H:%M:%S%:z").to_string())
    })
}

/// A day of an event that lasts whole days.
pub fn day(ms: i64) -> Value {
    Timestamp::from_millisecond(ms).map_or(Value::Null, |at| json!(at.strftime("%Y-%m-%d").to_string()))
}

/// When something is, as the API says it: whole days by their first and last, else moments in the reader's zone.
pub fn when(all_day: bool, start_ms: i64, end_ms: i64, time_zone: Option<&str>, clock: &Clock) -> Value {
    if all_day {
        return json!({"all_day": true, "start": day(start_ms), "end": day(end_ms - 1)});
    }
    json!({"all_day": false, "start": shown(start_ms, clock), "end": shown(end_ms, clock), "time_zone": time_zone})
}

/// The event as the API gives it. `emails`: the people's addresses too; without, only their names.
pub fn wire(kept: &Kept, calendar: &Calendar, clock: &Clock, emails: bool) -> Value {
    let event = &kept.event;
    if event.private && !calendar.whole {
        let mut out = when(event.all_day, event.start_ms, event.end_ms, None, clock);
        for (key, value) in [
            ("event_id", json!(kept.id)),
            ("version", json!(kept.version)),
            ("calendar_id", json!(calendar.id)),
            ("calendar", json!(calendar.name)),
            ("title", json!(BUSY)),
            ("busy", json!(event.busy)),
            ("private", json!(true)),
            ("can_change", json!(false)),
        ] {
            out[key] = value;
        }
        return out;
    }
    let mut out = when(
        event.all_day,
        event.start_ms,
        event.end_ms,
        event.time_zone.as_deref(),
        clock,
    );
    let people: Vec<Value> = event
        .attendees
        .iter()
        .map(|person| {
            let mut shown = json!({"name": called(person), "status": person["status"]});
            if emails {
                shown["email"] = person["email"].clone();
            }
            shown
        })
        .collect();
    for (key, value) in [
        ("event_id", json!(kept.id)),
        ("version", json!(kept.version)),
        ("calendar_id", json!(calendar.id)),
        ("calendar", json!(calendar.name)),
        ("title", json!(event.title)),
        ("description", json!(event.description)),
        ("location", json!(event.location)),
        ("attendees", json!(people)),
        ("busy", json!(event.busy)),
        ("recurring", json!(event.recurring)),
        ("private", json!(event.private)),
        // An invitation from someone else is theirs to change.
        ("can_change", json!(calendar.writable && event.mine)),
    ] {
        out[key] = value;
    }
    out
}

/// What to call a person of an event without giving their address away.
pub fn called(person: &Value) -> String {
    let name = person["name"].as_str().unwrap_or_default();
    let mail = person["email"].as_str().unwrap_or_default();
    if !name.is_empty() && !name.contains('@') {
        return name.to_string();
    }
    match mail.split_once('@') {
        Some((who, host)) => format!("{}…@{host}", who.chars().next().unwrap_or('?')),
        None => "?".into(),
    }
}

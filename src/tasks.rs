// SPDX-License-Identifier: GPL-3.0-or-later
//! Tasks, lists and who may see them: the one layer the devices' socket, the REST API and MCP all go through.
//!
//! - A **user** is a person; each device and each API token belongs to one.
//! - A **space** holds lists; its members are owners, editors (both may change what is in it) or viewers.
//! - A **list** is in one space; a **task** is in one list. Whoever is not a member of a task's space does not
//!   learn that it exists: asking for it by id is "not found", as for an id never used.
//! - The due date, the day the task is planned for ("My day") and the reminder are three separate fields. A date
//!   is a calendar date (`YYYY-MM-DD`) and never moves with a time zone; a time of day is wall-clock time in the
//!   hub's time zone; the reminder is a moment.
//! - Every change bumps `version` (the API's conflicts) and `updated_ms` (the devices' last-change-wins sync).
//!
//! The functions here change only the database; `hub` tells the devices and moves the reminders after them.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use ring::digest::{SHA256, digest as sha256};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value, json};

use crate::py::{self, Object};
use crate::store::{CLOCK_AHEAD_MS, TOMBSTONE_MS, now_ms};

pub const TITLE_MAX: usize = 500;
pub const NOTE_MAX: usize = 60_000;
pub const TAGS_MAX: usize = 20;
pub const TAG_MAX: usize = 32;
pub const SUBTASKS_MAX: usize = 100;
pub const ASSIGNEES_MAX: usize = 50;
pub const LIST_NAME_MAX: usize = 100;
pub const PAGE_DEFAULT: usize = 50;
pub const PAGE_MAX: usize = 200;
/// An `Idempotency-Key` (or MCP `request_id`) is remembered this long.
pub const KEY_KEPT_MS: i64 = 24 * 3600 * 1000;
/// A create with no key: the same one again from the same caller within this long gives back the first task.
pub const SAME_CREATE_MS: i64 = 10 * 60 * 1000;
pub const READ: &str = "tasks:read";
pub const WRITE: &str = "tasks:write";

// The hub's calendar

/// The hub's time zone: wall-clock times (a due time) and "today" are in it.
#[derive(Clone, Debug)]
pub struct Clock {
    pub zone: TimeZone,
    pub name: String,
}

impl Clock {
    /// `name` (IANA, such as `Europe/Kyiv`), else the system's zone, else UTC.
    pub fn new(name: &str) -> std::result::Result<Clock, String> {
        let zone = if name.is_empty() {
            TimeZone::system()
        } else {
            TimeZone::get(name).map_err(|error| format!("time zone {name}: {error}"))?
        };
        let name = zone.iana_name().unwrap_or("UTC").to_string();
        Ok(Clock { zone, name })
    }

    pub fn utc() -> Clock {
        Clock {
            zone: TimeZone::UTC,
            name: "UTC".into(),
        }
    }

    pub fn today(&self) -> Date {
        Timestamp::now().to_zoned_datetime(self.zone.clone()).date()
    }

    /// A moment as the date and the wall-clock time (`HH:MM`) here.
    pub fn split(&self, ms: i64) -> Option<(String, String)> {
        let at = Timestamp::from_millisecond(ms)
            .ok()?
            .to_zoned_datetime(self.zone.clone());
        Some((
            at.date().to_string(),
            format!("{:02}:{:02}", at.time().hour(), at.time().minute()),
        ))
    }

    /// The moment a date (at a time, else at its start) is here.
    pub fn moment(&self, date: &str, time: Option<&str>) -> Option<i64> {
        let date: Date = date.parse().ok()?;
        let (hour, minute) = match time {
            Some(time) => hour_minute(time)?,
            None => (0, 0),
        };
        let at = date.at(hour, minute, 0, 0).to_zoned_datetime(self.zone.clone()).ok()?;
        Some(at.timestamp().as_millisecond())
    }

    /// The first time after `after` that a reminder at `at`, repeating so, comes again. It steps on the wall clock
    /// here: a daily one at 10:00 stays at 10:00 across a change of summer time. A monthly one from the 31st comes
    /// on the last day of a shorter month, and goes on from there.
    pub fn next(&self, at: i64, repeat: &str, after: i64) -> Option<i64> {
        let step_ms: i64 = match repeat {
            "daily" => 86_400_000,
            "weekly" => 7 * 86_400_000,
            "monthly" => 30 * 86_400_000,
            "yearly" => 365 * 86_400_000,
            _ => return None,
        };
        let origin = Timestamp::from_millisecond(at)
            .ok()?
            .to_zoned_datetime(self.zone.clone());
        let after_steps = |steps: i64| -> Option<i64> {
            let span = match repeat {
                "daily" => jiff::Span::new().try_days(steps),
                "weekly" => jiff::Span::new().try_weeks(steps),
                "monthly" => jiff::Span::new().try_months(steps),
                _ => jiff::Span::new().try_years(steps),
            }
            .ok()?;
            Some(origin.checked_add(span).ok()?.timestamp().as_millisecond())
        };
        // A hub that was off for long: start near the end, step back if past it, then on to the first one after.
        let mut steps = ((after - at) / step_ms).max(0);
        while steps > 0 && after_steps(steps)? > after {
            steps -= 1;
        }
        loop {
            steps += 1;
            let ms = after_steps(steps)?;
            if ms > after {
                return Some(ms);
            }
        }
    }

    /// A moment as RFC 3339 with this zone's offset, as people here read it.
    pub fn show(&self, ms: i64) -> Value {
        match Timestamp::from_millisecond(ms) {
            Ok(at) => json!(
                at.to_zoned_datetime(self.zone.clone())
                    .strftime("%Y-%m-%dT%H:%M:%S%:z")
                    .to_string()
            ),
            Err(_) => Value::Null,
        }
    }

    /// A moment given as text: RFC 3339 with an offset or `Z`, or a wall-clock `YYYY-MM-DDTHH:MM[:SS]` taken
    /// as here.
    pub fn parse_moment(&self, text: &str) -> Option<i64> {
        let text = text.trim();
        if let Ok(at) = text.parse::<Timestamp>() {
            return Some(at.as_millisecond());
        }
        let local: jiff::civil::DateTime = text.parse().ok()?;
        Some(
            local
                .to_zoned_datetime(self.zone.clone())
                .ok()?
                .timestamp()
                .as_millisecond(),
        )
    }

    /// A date given as text: `YYYY-MM-DD`, or `today` / `tomorrow` here.
    pub fn parse_date(&self, text: &str) -> Option<String> {
        match text.trim() {
            "today" => Some(self.today().to_string()),
            "tomorrow" => self.today().tomorrow().ok().map(|day| day.to_string()),
            text => valid_date(text),
        }
    }
}

/// `YYYY-MM-DD` that is a real date, as it is.
pub fn valid_date(text: &str) -> Option<String> {
    let parsed: Date = text.parse().ok()?;
    (text.len() == 10 && parsed.to_string() == text).then(|| text.to_string())
}

fn hour_minute(text: &str) -> Option<(i8, i8)> {
    let (hour, minute) = text.split_once(':')?;
    if hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    let (hour, minute): (i8, i8) = (hour.parse().ok()?, minute.parse().ok()?);
    ((0..24).contains(&hour) && (0..60).contains(&minute)).then_some((hour, minute))
}

/// `HH:MM` on the 24-hour clock, as it is.
pub fn valid_time(text: &str) -> Option<String> {
    hour_minute(text).map(|(hour, minute)| format!("{hour:02}:{minute:02}"))
}

pub const REPEATS: [&str; 4] = ["daily", "weekly", "monthly", "yearly"];

pub fn valid_repeat(text: &str) -> Option<String> {
    REPEATS.contains(&text).then(|| text.to_string())
}

pub fn utc(ms: i64) -> Value {
    match Timestamp::from_millisecond(ms) {
        Ok(at) => json!(at.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
        Err(_) => Value::Null,
    }
}

// Who asks

/// Whoever a request comes from: a person, through a device, an API token or an MCP client.
#[derive(Clone, Debug)]
pub struct Actor {
    pub user_id: String,
    /// The token lets it change things (`tasks:write`), not only read.
    pub write: bool,
    /// Its own id (`device:…`, `token:…`, `oauth:…`): an idempotency key is one caller's.
    pub principal: String,
}

#[derive(Debug)]
pub enum Error {
    /// No such thing, or not one the caller may see (the two are not told apart).
    NotFound(&'static str),
    /// A token that only reads asked to change something.
    Scope,
    /// The caller sees it but may not change it (a viewer of the space).
    Forbidden(String),
    Invalid {
        field: String,
        message: String,
    },
    /// `expected_version` is not the task's version any more; here is what it is now.
    Conflict(Box<Task>),
    /// The idempotency key came back with another request.
    KeyReused,
    /// A person's default list (`Tasks`, in their own space) is never deleted.
    DefaultList,
    /// The e-mail is another person's.
    EmailTaken,
    Db(rusqlite::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Error {
        Error::Db(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn invalid(field: &str, message: impl Into<String>) -> Error {
    Error::Invalid {
        field: field.into(),
        message: message.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Editor,
    Viewer,
}

impl Role {
    fn of(text: &str) -> Role {
        match text {
            "owner" => Role::Owner,
            "editor" => Role::Editor,
            _ => Role::Viewer,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Editor => "editor",
            Role::Viewer => "viewer",
        }
    }

    pub fn writes(self) -> bool {
        self != Role::Viewer
    }
}

/// Board guests have a virtual navigation group, never a row in space_members.
fn list_role(db: &Connection, user: &str, list: &str) -> Result<Option<Role>> {
    Ok(db
        .query_row(
            "SELECT role FROM list_access WHERE user_id=? AND list_id=?",
            [user, list],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|s| Role::of(&s)))
}

pub fn list_layouts(db: &Connection, user: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let mut statement = db.prepare(
        "SELECT p.list_id,p.layout FROM member_list_layout p
         JOIN list_access a ON a.list_id=p.list_id AND a.user_id=p.person_id WHERE p.person_id=?",
    )?;
    Ok(statement
        .query_map([user], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn set_layout(db: &Connection, actor: &Actor, list: &str, layout: &str) -> Result<Value> {
    if !actor.write {
        return Err(Error::Scope);
    }
    list_role(db, &actor.user_id, list)?.ok_or(Error::NotFound("list"))?;
    if !matches!(layout, "list" | "board") {
        return Err(invalid("layout", "expected list or board"));
    }
    db.execute(
        "INSERT INTO member_list_layout(person_id,list_id,layout) VALUES (?,?,?)
         ON CONFLICT(person_id,list_id) DO UPDATE SET layout=excluded.layout",
        params![actor.user_id, list, layout],
    )?;
    Ok(json!({"t":"team_layout_changed","list_id":list,"layout":layout}))
}

fn write_board(db: &Connection, actor: &Actor, list: &str) -> Result<()> {
    let r = list_role(db, &actor.user_id, list)?.ok_or(Error::NotFound("list"))?;
    if !actor.write {
        return Err(Error::Scope);
    }
    if !r.writes() {
        return Err(Error::Forbidden("read-only board".into()));
    }
    Ok(())
}

pub fn guests(db: &Connection, list: &str) -> Result<Vec<String>> {
    let mut q = db.prepare("SELECT user_id FROM board_access WHERE list_id=? AND accepted=1")?;
    Ok(q.query_map([list], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

pub fn board_invite(
    db: &Connection,
    actor: &Actor,
    list: &str,
    person: Option<&str>,
    email: Option<&str>,
    access: &str,
) -> Result<Option<String>> {
    let board = list_row(db, list)?.ok_or(Error::NotFound("list"))?;
    owns(db, actor, &board.space_id)?;
    if board.is_default || is_personal(db, &board.space_id, &actor.user_id)? {
        return Err(invalid("list_id", "choose a shared board"));
    }
    if !matches!(access, "viewer" | "editor") {
        return Err(invalid("role", "editor or viewer"));
    }
    let user = match (person, email) {
        (Some(id), None) if shares_a_space(db, &actor.user_id, id)? => id.to_owned(),
        (None, Some(mail)) => {
            let addr = invite_mail_address(mail).ok_or_else(|| invalid("email", "invalid email"))?;
            let found = db
                .query_row("SELECT id FROM users WHERE email=? COLLATE NOCASE", [addr], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?;
            let Some(id) = found else { return Ok(None) };
            id
        }
        _ => return Err(Error::NotFound("person")),
    };
    if list_role(db, &user, list)?.is_some() {
        return Ok(None);
    }
    let id = format!("board:{}", crate::random::id());
    db.execute(
        "INSERT INTO board_access(id,list_id,user_id,invited_by,role,expires_ms) VALUES(?,?,?,?,?,?)
        ON CONFLICT(list_id,user_id) DO UPDATE SET id=excluded.id,invited_by=excluded.invited_by,
        role=excluded.role,expires_ms=excluded.expires_ms WHERE accepted=0",
        params![id, list, user, actor.user_id, access, now_ms() + SPACE_INVITE_MS],
    )?;
    Ok(Some(user))
}

fn board_invites(db: &Connection, user: &str) -> Result<Vec<Value>> {
    let mut q = db.prepare(
        "SELECT a.id,a.list_id,l.name,a.role,a.expires_ms FROM board_access a
        JOIN lists l ON l.id=a.list_id JOIN space_members m ON m.space_id=l.space_id AND m.user_id=a.invited_by
        WHERE m.role='owner' AND l.deleted=0 AND a.user_id=? AND a.accepted=0 AND a.expires_ms>?",
    )?;
    Ok(q.query_map(params![user, now_ms()], |r| {
        Ok(json!({
            "id":r.get::<_,String>(0)?,"list_id":r.get::<_,String>(1)?,"space_name":r.get::<_,String>(2)?,
            "role":r.get::<_,String>(3)?,"expires_ms":r.get::<_,i64>(4)?
        }))
    })?
    .collect::<rusqlite::Result<_>>()?)
}

fn accept_board(db: &Connection, actor: &Actor, id: &str) -> Result<(String, bool)> {
    let tx = db.unchecked_transaction()?;
    let list = board_invites(&tx, &actor.user_id)?
        .into_iter()
        .find(|v| v["id"] == id)
        .and_then(|v| v["list_id"].as_str().map(str::to_owned))
        .ok_or(Error::NotFound("invite"))?;
    if list_role(&tx, &actor.user_id, &list)?.is_some() {
        return Err(Error::NotFound("invite"));
    }
    tx.execute(
        "UPDATE board_access SET accepted=1 WHERE id=? AND user_id=?",
        params![id, actor.user_id],
    )?;
    tx.commit()?;
    Ok((format!("board:{list}"), true))
}

pub fn board_for_event(db: &Connection, event: &Value) -> Result<Option<String>> {
    match event["t"].as_str() {
        Some("list") => Ok(event["list"]["id"]
            .as_str()
            .or_else(|| event["id"].as_str())
            .map(str::to_owned)),
        Some("task" | "comment") => {
            let id = event["task"]["id"]
                .as_str()
                .or_else(|| event["comment"]["task_id"].as_str())
                .or_else(|| event["task_id"].as_str())
                .or_else(|| event["id"].as_str());
            let Some(id) = id else { return Ok(None) };
            Ok(db
                .query_row("SELECT list_id FROM tasks WHERE id=?", [id], |r| r.get(0))
                .optional()?)
        }
        _ => Ok(None),
    }
}

fn role(db: &Connection, user: &str, space: &str) -> Result<Option<Role>> {
    Ok(db
        .query_row(
            "SELECT role FROM space_members WHERE user_id = ? AND space_id = ?",
            [user, space],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|text| Role::of(&text)))
}

/// The caller may read what is in `space` (else: not found).
fn readable(db: &Connection, actor: &Actor, space: &str, what: &'static str) -> Result<Role> {
    role(db, &actor.user_id, space)?.ok_or(Error::NotFound(what))
}

/// The caller may change what is in `space`.
fn writable(db: &Connection, actor: &Actor, space: &str, what: &'static str) -> Result<()> {
    let role = readable(db, actor, space, what)?;
    if !actor.write {
        return Err(Error::Scope);
    }
    if !role.writes() {
        return Err(Error::Forbidden(format!("you only view this {what}'s space")));
    }
    Ok(())
}

/// The spaces a person is in, with their role there.
pub fn spaces(db: &Connection, user: &str) -> Result<Vec<(String, String, Role)>> {
    let mut query = db.prepare(
        "SELECT s.id, s.name, m.role FROM spaces s JOIN space_members m ON m.space_id = s.id \
         WHERE m.user_id = ? ORDER BY s.created_ms, s.rowid",
    )?;
    let rows = query.query_map([user], |row| {
        Ok((row.get(0)?, row.get(1)?, Role::of(&row.get::<_, String>(2)?)))
    })?;
    let mut result: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
    let mut guest=db.prepare("SELECT a.space_id,l.name,a.role FROM list_access a JOIN lists l ON a.list_id=l.id WHERE a.user_id=? AND a.space_id LIKE 'board:%'")?;
    result.extend(
        guest
            .query_map([user], |r| {
                Ok((r.get(0)?, r.get(1)?, Role::of(&r.get::<_, String>(2)?)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(result)
}

/// The users of a space: whom its tasks are told to.
pub fn members(db: &Connection, space: &str) -> Result<Vec<String>> {
    if let Some(list) = space.strip_prefix("board:") {
        let mut q = db.prepare("SELECT user_id FROM list_access WHERE list_id=?")?;
        return Ok(q.query_map([list], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?);
    }
    let mut query = db.prepare("SELECT user_id FROM space_members WHERE space_id = ?")?;
    Ok(query
        .query_map([space], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

// People

pub fn user_name(db: &Connection, user: &str) -> Result<Option<String>> {
    Ok(db
        .query_row("SELECT name FROM users WHERE id = ?", [user], |row| row.get(0))
        .optional()?)
}

/// A new person with a space of their own (they own it) and a first list there.
pub fn add_user(db: &Connection, name: &str) -> Result<(String, String, String)> {
    let name = py::clean(name, 60);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    let now = now_ms();
    let (user, space, list) = (crate::random::id(), crate::random::id(), crate::random::id());
    db.execute(
        "INSERT INTO users (id, name, created_ms) VALUES (?, ?, ?)",
        params![user, name, now],
    )?;
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, 'Personal', ?)",
        params![space, now],
    )?;
    db.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'owner')",
        params![space, user],
    )?;
    db.execute(
        "INSERT INTO lists (id, space_id, name, position, is_default, created_ms, updated_ms) \
         VALUES (?, ?, 'Tasks', 0, 1, ?, ?)",
        params![list, space, now, now],
    )?;
    Ok((user, space, list))
}

pub fn users(db: &Connection) -> Result<Vec<Value>> {
    let mut query = db.prepare("SELECT id, name, created_ms, email FROM users ORDER BY created_ms, rowid")?;
    let rows = query.query_map([], |row| {
        Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?,
                  "created_ms": row.get::<_, i64>(2)?, "email": row.get::<_, Option<String>>(3)?}))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// Teams: who is in which space

/// A person of a space as devices get them: `{space_id, person_id, name, role}`.
pub fn member_wire(db: &Connection, space: &str, person: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT u.name,m.role FROM list_access m JOIN users u ON u.id=m.user_id WHERE 'board:'||m.list_id=?1 AND m.user_id=?2 UNION ALL SELECT u.name, m.role FROM space_members m JOIN users u ON u.id = m.user_id \
             WHERE m.space_id = ?1 AND m.user_id = ?2",
            [space, person],
            |row| {
                Ok(
                    json!({"space_id": space, "person_id": person, "name": row.get::<_, String>(0)?,
                            "role": row.get::<_, String>(1)?}),
                )
            },
        )
        .optional()?)
}

/// Who the person is, their spaces (with their role there) and the people of those spaces: the welcome's `me`,
/// `spaces` and `members`.
pub fn team_of(db: &Connection, user: &str) -> Result<Value> {
    let spaces = spaces(db, user)?;
    let mut members = Vec::new();
    for (space, _, _) in &spaces {
        for person in self::members(db, space)? {
            members.extend(member_wire(db, space, &person)?);
        }
    }
    let mut q = db.prepare("SELECT a.list_id,a.user_id FROM board_access a JOIN lists l ON l.id=a.list_id JOIN space_members m ON m.space_id=l.space_id WHERE a.accepted=1 AND m.user_id=? AND l.deleted=0")?;
    for row in q.query_map([user], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (list, guest) = row?;
        members.extend(member_wire(db, &format!("board:{list}"), &guest)?);
    }
    Ok(json!({
        "board_invites":true,
        "me": me_wire(db, user)?,
        "spaces": spaces.iter().map(|(id, name, role)| json!({"id": id, "name": name, "role": role.name()}))
            .collect::<Vec<_>>(),
        "members": members,
    }))
}

/// A space shared by its people, made by the caller (its owner), with a first list of the same name.
pub fn create_space(db: &Connection, actor: &Actor, name: &str) -> Result<(String, List)> {
    create_space_once(db, actor, name, None).map(|(space, list, _)| (space, list))
}

/// The existing request ledger stores the first list id under a separate key namespace.
/// Replays are subject to current membership. Never recreate a deleted workspace from a retry.
pub fn create_space_once(
    db: &Connection,
    actor: &Actor,
    name: &str,
    key: Option<&str>,
) -> Result<(String, List, bool)> {
    if !actor.write {
        return Err(Error::Scope);
    }
    let name = py::clean(name, LIST_NAME_MAX);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    if key.is_some_and(|k| k.is_empty() || k.len() > 200) {
        return Err(invalid("idempotency_key", "from 1 to 200 characters"));
    }
    let tx = db.unchecked_transaction()?;
    let db = &*tx;
    let now = now_ms();
    let key = key.map(|k| format!("space:{k}"));
    if let Some(key) = &key {
        db.execute("DELETE FROM idempotency WHERE created_ms < ?", [now - KEY_KEPT_MS])?;
        let previous: Option<(String, String)> = db
            .query_row(
                "SELECT fingerprint,task_id FROM idempotency WHERE principal=? AND key=?",
                params![actor.principal, key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((fingerprint, id)) = previous {
            if fingerprint != crate::store::digest(&name) {
                return Err(Error::KeyReused);
            }
            let list = list_row(db, &id)?.ok_or(Error::NotFound("space"))?;
            owns(db, actor, &list.space_id)?;
            tx.commit()?;
            return Ok((list.space_id.clone(), list, true));
        }
    }
    let space = crate::random::id();
    db.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, ?, ?)",
        params![space, name, now],
    )?;
    db.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'owner')",
        params![space, actor.user_id],
    )?;
    let list = create_list(db, actor, &name, Some(&space))?;
    if let Some(key) = key {
        db.execute(
            "INSERT INTO idempotency(principal,key,fingerprint,task_id,created_ms) VALUES (?,?,?,?,?)",
            params![actor.principal, key, crate::store::digest(&name), list.id, now],
        )?;
    }
    tx.commit()?;
    Ok((space, list, false))
}

/// A preview is bound to the owner's exact workspace and its current contents.
pub fn space_preview(db: &Connection, actor: &Actor, space: &str) -> Result<Value> {
    owns(db, actor, space)?;
    if space.starts_with("board:")
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM lists WHERE space_id=? AND is_default=1)",
            [space],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(Error::DefaultList);
    }
    let name: String = db.query_row("SELECT name FROM spaces WHERE id=?", [space], |r| r.get(0))?;
    let mut q=db.prepare("SELECT 'l',id,updated_ms FROM lists WHERE space_id=?1 AND deleted=0
        UNION ALL SELECT 't',t.id,t.version FROM tasks t JOIN lists l ON t.list_id=l.id WHERE l.space_id=?1 AND t.deleted=0
        UNION ALL SELECT 'm',user_id,role FROM space_members WHERE space_id=?1
        UNION ALL SELECT 'c',c.id,c.updated_ms FROM comments c JOIN tasks t ON c.task_id=t.id JOIN lists l ON t.list_id=l.id WHERE l.space_id=?1 AND c.deleted=0
        UNION ALL SELECT 'a',a.id,0 FROM attachments a JOIN tasks t ON a.task_id=t.id JOIN lists l ON t.list_id=l.id WHERE l.space_id=?1
        ORDER BY 1,2")?;
    let mut hash = ring::digest::Context::new(&SHA256);
    hash.update(json!([space, name, actor.user_id]).to_string().as_bytes());
    let (mut lists, mut tasks) = (0, 0);
    let mut rows = q.query([space])?;
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        lists += i64::from(kind == "l");
        tasks += i64::from(kind == "t");
        let id: String = row.get(1)?;
        let stamp = if kind == "m" {
            row.get::<_, String>(2)?
        } else {
            row.get::<_, i64>(2)?.to_string()
        };
        hash.update(json!([kind, id, stamp]).to_string().as_bytes());
    }
    Ok(json!({"space_id":space,"name":name,"lists":lists,"tasks":tasks,"revision":hex::encode(hash.finish().as_ref())}))
}

pub fn rename_space(db: &Connection, actor: &Actor, space: &str, name: &str) -> Result<String> {
    space_preview(db, actor, space)?;
    let name = py::clean(name, LIST_NAME_MAX);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    db.execute("UPDATE spaces SET name=? WHERE id=?", params![name, space])?;
    Ok(name)
}

pub struct RemovedSpace {
    pub recipients: Vec<(String, String)>,
    pub lists: Vec<DeletedList>,
}

pub fn delete_space(db: &Connection, actor: &Actor, space: &str, name: &str, revision: &str) -> Result<RemovedSpace> {
    let tx = db.unchecked_transaction()?;
    let current = space_preview(&tx, actor, space)?;
    if current["name"] != name || current["revision"] != revision {
        return Err(invalid("revision", "workspace changed"));
    }
    let mut recipients: Vec<_> = members(&tx, space)?
        .into_iter()
        .map(|p| (p, space.to_owned()))
        .collect();
    let lists = {
        let mut q = tx.prepare("SELECT id,updated_ms FROM lists WHERE space_id=?")?;
        q.query_map([space], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut removed = Vec::new();
    for (id, stamp) in lists {
        recipients.extend(guests(&tx, &id)?.into_iter().map(|p| (p, format!("board:{id}"))));
        let gone = erase_list(&tx, &id, space.to_string(), now_ms().max(stamp.saturating_add(1)))?;
        removed.push(gone);
    }
    tx.execute("DELETE FROM person_invites WHERE space_id=?", [space])?;
    tx.execute("DELETE FROM spaces WHERE id=?", [space])?;
    tx.commit()?;
    Ok(RemovedSpace {
        recipients,
        lists: removed,
    })
}

/// The caller owns `space` (to change who is in it).
fn owns(db: &Connection, actor: &Actor, space: &str) -> Result<()> {
    let role = readable(db, actor, space, "space")?;
    if !actor.write {
        return Err(Error::Scope);
    }
    if role != Role::Owner {
        return Err(Error::Forbidden("only the space's owners change who is in it".into()));
    }
    Ok(())
}

fn owners(db: &Connection, space: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT COUNT(*) FROM space_members WHERE space_id = ? AND role = 'owner'",
        [space],
        |row| row.get(0),
    )?)
}

/// Whether `person` is in some space with `user`: the people `user` may put in a space or invite by id. Anyone
/// else, and an id of no one, are refused alike (`NotFound("person")`), so ids cannot be probed.
fn shares_a_space(db: &Connection, user: &str, person: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM space_members a JOIN space_members b ON b.space_id = a.space_id
              WHERE a.user_id = ? AND b.user_id = ? LIMIT 1",
            params![user, person],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Puts a person in a space with a role, or changes their role there: whether they are new to it. Only someone
/// who already shares a space with `actor` (a member of this one included); anyone else is not found.
pub fn set_member(db: &Connection, actor: &Actor, space: &str, person: &str, role_name: &str) -> Result<bool> {
    owns(db, actor, space)?;
    let role = match role_name {
        "owner" | "editor" | "viewer" => role_name,
        _ => return Err(invalid("role", "owner, editor or viewer")),
    };
    if !shares_a_space(db, &actor.user_id, person)? {
        return Err(Error::NotFound("person"));
    }
    let before = self::role(db, person, space)?;
    if before == Some(Role::Owner) && role != "owner" && owners(db, space)? == 1 {
        return Err(invalid("role", "a space keeps at least one owner"));
    }
    db.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?) \
         ON CONFLICT(space_id, user_id) DO UPDATE SET role = excluded.role",
        params![space, person, role],
    )?;
    Ok(before.is_none())
}

/// Changes the role of someone already in a space (or a guest of `board:<list>`); no one is put in by it. On a cloud
/// hub people come in only by accepting an invitation.
pub fn change_role(db: &Connection, actor: &Actor, space: &str, person: &str, role_name: &str) -> Result<()> {
    if let Some(list) = space.strip_prefix("board:") {
        return change_guest(db, actor, list, person, role_name);
    }
    owns(db, actor, space)?;
    if role(db, person, space)?.is_none() {
        return Err(if shares_a_space(db, &actor.user_id, person)? {
            invalid(
                "person_id",
                "not in the space yet: invite them, they join once they accept",
            )
        } else {
            Error::NotFound("person")
        });
    }
    set_member(db, actor, space, person, role_name).map(|_| ())
}

/// The space's owner gives a board's guest another role.
fn change_guest(db: &Connection, actor: &Actor, list: &str, person: &str, role_name: &str) -> Result<()> {
    let board = list_row(db, list)?.ok_or(Error::NotFound("space"))?;
    owns(db, actor, &board.space_id)?;
    if !matches!(role_name, "editor" | "viewer") {
        return Err(invalid("role", "editor or viewer"));
    }
    let changed = db.execute(
        "UPDATE board_access SET role = ? WHERE list_id = ? AND user_id = ? AND accepted = 1",
        params![role_name, list, person],
    )?;
    if changed == 0 {
        return Err(Error::NotFound("member"));
    }
    Ok(())
}

/// Takes a guest off a board (an owner of its space does it, or the guest leaves): the board's tasks that had them
/// assigned, as they are now.
fn remove_guest(db: &Connection, actor: &Actor, list: &str, person: &str) -> Result<Vec<Task>> {
    let board = list_row(db, list)?.ok_or(Error::NotFound("space"))?;
    if person != actor.user_id {
        owns(db, actor, &board.space_id)?;
    } else if !actor.write {
        return Err(Error::Scope);
    }
    let gone = db.execute(
        "DELETE FROM board_access WHERE list_id = ? AND user_id = ? AND accepted = 1",
        [list, person],
    )?;
    if gone == 0 {
        return Err(Error::NotFound("member"));
    }
    void_mailed_invites(db, &board.space_id, Some(list), person)?;
    let tasks = tasks_in_space(db, &board.space_id)?;
    unassign(db, tasks.into_iter().filter(|task| task.list_id == list), person)
}

/// `person` taken off these tasks: those that had them, as they are now.
fn unassign(db: &Connection, tasks: impl Iterator<Item = Task>, person: &str) -> Result<Vec<Task>> {
    let mut changed = Vec::new();
    for mut task in tasks {
        if task.assignees.iter().any(|assigned| assigned == person) {
            task.assignees.retain(|assigned| assigned != person);
            task.touched();
            save(db, &task)?;
            changed.push(task);
        }
    }
    Ok(changed)
}

const SPACE_INVITE_MS: i64 = 7 * 24 * 3600 * 1000;

fn space_invite_wire(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>(0)?, "space_id": row.get::<_, String>(1)?,
        "person_id": row.get::<_, String>(2)?, "invited_by": row.get::<_, String>(3)?,
        "role": row.get::<_, String>(4)?, "expires_ms": row.get::<_, i64>(5)?,
        "space_name": row.get::<_, String>(6)?,
    }))
}

/// Invite a person who already shares a space with `actor`, without changing membership until they accept.
pub fn create_space_invite(
    db: &Connection,
    actor: &Actor,
    space: &str,
    person: &str,
    role_name: &str,
) -> Result<Value> {
    owns(db, actor, space)?;
    if !matches!(role_name, "editor" | "viewer") {
        return Err(invalid("role", "editor or viewer"));
    }
    // No one unknown to the inviter is sent invites (others come by email), and ids cannot be probed.
    if !shares_a_space(db, &actor.user_id, person)? {
        return Err(Error::NotFound("person"));
    }
    if role(db, person, space)?.is_some() {
        return Err(invalid("person_id", "already a space member"));
    }
    let id = crate::random::id();
    let expires_ms = now_ms() + SPACE_INVITE_MS;
    db.execute(
        "INSERT INTO space_invites (id, space_id, person_id, invited_by, role, expires_ms)
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(space_id, person_id) DO UPDATE SET
         id=excluded.id, invited_by=excluded.invited_by, role=excluded.role, expires_ms=excluded.expires_ms",
        params![id, space, person, actor.user_id, role_name, expires_ms],
    )?;
    Ok(db.query_row(
        "SELECT i.id, i.space_id, i.person_id, i.invited_by, i.role, i.expires_ms, s.name
           FROM space_invites i JOIN spaces s ON s.id=i.space_id WHERE i.id=?",
        [id],
        space_invite_wire,
    )?)
}

/// Only invitations addressed to this person, issued by a current owner.
pub fn space_invites(db: &Connection, actor: &Actor) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT i.id, i.space_id, i.person_id, i.invited_by, i.role, i.expires_ms, s.name
         FROM space_invites i JOIN spaces s ON s.id=i.space_id
         JOIN space_members m ON m.space_id=i.space_id AND m.user_id=i.invited_by AND m.role='owner'
         WHERE i.person_id=? AND i.expires_ms>? ORDER BY i.expires_ms, i.id",
    )?;
    let mut pending: Vec<_> = query
        .query_map(params![actor.user_id, now_ms()], space_invite_wire)?
        .collect::<rusqlite::Result<_>>()?;
    pending.extend(board_invites(db, &actor.user_id)?);
    Ok(pending)
}

/// Consume a live invitation atomically; never overwrite a role assigned since issuance.
pub fn accept_space_invite(db: &Connection, actor: &Actor, id: &str) -> Result<(String, bool)> {
    if !actor.write {
        return Err(Error::Scope);
    }
    if id.starts_with("board:") {
        return accept_board(db, actor, id);
    }
    let tx = db.unchecked_transaction()?;
    let (space, new_role): (String, String) = tx
        .query_row(
            "SELECT i.space_id, i.role FROM space_invites i JOIN space_members m
         ON m.space_id=i.space_id AND m.user_id=i.invited_by AND m.role='owner'
         WHERE i.id=? AND i.person_id=? AND i.expires_ms>?",
            params![id, actor.user_id, now_ms()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("invite"))?;
    let new = tx.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?)
         ON CONFLICT(space_id, user_id) DO NOTHING",
        params![space, actor.user_id, new_role],
    )? > 0;
    tx.execute("DELETE FROM space_invites WHERE id=?", [id])?;
    tx.commit()?;
    Ok((space, new))
}

/// Revoke a pending invitation as a current owner.
pub fn revoke_space_invite(db: &Connection, actor: &Actor, id: &str) -> Result<()> {
    if id.starts_with("board:") {
        let (space, list, person): (String, String, String) = db
            .query_row(
                "SELECT l.space_id,l.id,a.user_id FROM board_access a JOIN lists l ON a.list_id=l.id
                 WHERE a.id=? AND a.accepted=0",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or(Error::NotFound("invite"))?;
        owns(db, actor, &space)?;
        void_mailed_invites(db, &space, Some(&list), &person)?;
        db.execute("DELETE FROM board_access WHERE id=?", [id])?;
        return Ok(());
    }
    let space: String = db
        .query_row("SELECT space_id FROM space_invites WHERE id=?", [id], |row| row.get(0))
        .optional()?
        .ok_or(Error::NotFound("invite"))?;
    owns(db, actor, &space)?;
    db.execute("DELETE FROM space_invites WHERE id=?", [id])?;
    Ok(())
}

/// An invitation as it is mailed. `code` is a secret: never log or expose it, nor the link that holds it.
pub struct InviteMail<'a> {
    /// As it is typed: `ABCD-EFGH-JKLM-NPQR`.
    pub code: &'a str,
    /// The website's page that takes the code (a cloud hub only).
    pub link: Option<&'a str>,
    pub inviter: &'a str,
    pub place: &'a str,
    /// One list is shared, not a whole space.
    pub list: bool,
    pub lang: crate::letter::Lang,
}

/// Trusted, non-blocking acceptance into a private delivery queue (the address, the invitation).
/// A positive acknowledgement means queued, never delivered.
pub type InviteMailSink = dyn Fn(&str, &InviteMail) -> bool + Send + Sync;

/// What a mailed invitation shares.
#[derive(Clone, Copy)]
pub enum Shared<'a> {
    Space(&'a str),
    List(&'a str),
}

fn invite_mail_address(email: &str) -> Option<String> {
    let email = email.trim();
    let (local, domain) = email.split_once('@')?;
    if email.len() > 254
        || local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".!#$%&'*+-/=?^_`{|}~".contains(&c))
        || !domain.contains('.')
        || !domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return None;
    }
    Some(format!("{local}@{}", domain.to_ascii_lowercase()))
}

/// Letters of a mailed invitation's code (80 bits).
const MAIL_CODE_LENGTH: usize = 16;
/// Invitations one person mails in a day, and those one address gets in a day from everyone.
const MAILS_PER_INVITER: i64 = 20;
const MAILS_PER_ADDRESS: i64 = 5;

/// A name someone gave themselves or a space, in a letter to a stranger: one line and nothing a mail program would
/// make a link of. Empty if it is not fit.
fn mailed_name(name: &str) -> String {
    let name = crate::hub::one_line(name);
    let chars: Vec<char> = name.chars().collect();
    let domain = chars
        .windows(4)
        .any(|part| part[0].is_alphanumeric() && part[1] == '.' && part[2].is_alphabetic() && part[3].is_alphabetic());
    if domain || name.contains(['/', '\\', '@']) {
        return String::new();
    }
    chars.into_iter().take(60).collect()
}

/// Mails a one-time invitation to `email`: to a space, or to one list of it. The answer is the same whether the
/// address has an account or not. The database keeps the code's hash, never the code, and the address until the
/// invitation runs out (it is who the code lets in). A newer invitation of the address to the same place replaces
/// the one before. `app_url`: the website, for the link.
pub fn queue_email_invite(
    db: &Connection,
    actor: &Actor,
    shared: Shared,
    email: &str,
    role: &str,
    app_url: Option<&str>,
    queue: Option<&InviteMailSink>,
) -> Result<()> {
    let queue = queue.ok_or_else(|| invalid("mail_unavailable", "no email provider configured"))?;
    let (space, list, place) = match shared {
        Shared::Space(space) => {
            owns(db, actor, space)?;
            let name: String = db.query_row("SELECT name FROM spaces WHERE id=?", [space], |r| r.get(0))?;
            (space.to_owned(), None, name)
        }
        Shared::List(list) => {
            let board = list_row(db, list)?.ok_or(Error::NotFound("list"))?;
            owns(db, actor, &board.space_id)?;
            if board.is_default || is_personal(db, &board.space_id, &actor.user_id)? {
                return Err(invalid("list_id", "choose a shared board"));
            }
            (board.space_id, Some(list), board.name)
        }
    };
    let email = invite_mail_address(email).ok_or_else(|| invalid("email", "unsupported email address"))?;
    let kept = email.to_lowercase();
    if !matches!(role, "editor" | "viewer") {
        return Err(invalid("role", "editor or viewer"));
    }
    if let (Some(list), Some(person)) = (list, person_by_email(db, &kept)?)
        && list_role(db, &person, list)?.is_some()
    {
        return Ok(()); // they have it already
    }
    let now = now_ms();
    let day = now - 24 * 3600 * 1000;
    let tx = db.unchecked_transaction()?;
    forget_mailed_invites(&tx)?;
    let count = |column: &str, value: &str| {
        tx.query_row(
            &format!("SELECT COUNT(*) FROM email_space_invites WHERE {column}=? AND created_ms>?"),
            params![value, day],
            |r| r.get::<_, i64>(0),
        )
    };
    if count("invited_by", &actor.user_id)? >= MAILS_PER_INVITER || count("email", &kept)? >= MAILS_PER_ADDRESS {
        return Err(invalid("mail_rate_limit", "too many invitations"));
    }
    let code = crate::joining::code_of(MAIL_CODE_LENGTH);
    let hash = mailed_hash(&code);
    tx.execute(
        "INSERT INTO email_space_invites (code_hash,space_id,list_id,email,invited_by,role,created_ms,expires_ms)
         VALUES (?,?,?,?,?,?,?,?)",
        params![hash, space, list, kept, actor.user_id, role, now, now + SPACE_INVITE_MS],
    )?;
    // Publish only once the claim is durable. A full/closed provider queue has not
    // taken ownership of the code, so invalidate that unused hash immediately.
    tx.commit()?;
    // In the language of who reads it, if they have an account, else of who invites.
    let reader = match person_by_email(db, &kept)? {
        Some(person) => person_lang(db, &person)?,
        None => None,
    };
    let lang = match reader {
        Some(lang) => lang,
        None => person_lang(db, &actor.user_id)?.unwrap_or_default(),
    };
    // After `#`: the code stays in the browser, out of every server's log and of `Referer`.
    let link = app_url.map(|url| format!("{url}/join#{code}"));
    let mail = InviteMail {
        code: &crate::joining::shown(&code),
        link: link.as_deref(),
        inviter: &mailed_name(&user_name(db, &actor.user_id)?.unwrap_or_default()),
        place: &mailed_name(&place),
        list: list.is_some(),
        lang,
    };
    if !queue(&email, &mail) {
        db.execute("DELETE FROM email_space_invites WHERE code_hash=?", [&hash])?;
        return Err(invalid("mail_failed", "email could not be queued"));
    }
    db.execute(
        "UPDATE email_space_invites SET used_ms=?1 WHERE used_ms IS NULL AND email=?2 AND space_id=?3 AND list_id IS ?4
         AND code_hash<>?5",
        params![now, kept, space, list, hash],
    )?;
    Ok(())
}

/// Mailed invitations that ran out go, with their addresses.
pub fn forget_mailed_invites(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM email_space_invites WHERE expires_ms < ?", [now_ms()])?;
    Ok(())
}

fn mailed_hash(code: &str) -> String {
    hex::encode(sha256(&SHA256, code.as_bytes()).as_ref())
}

/// The hash of a code as given: letters in any case and with any dashes, or one mailed before codes were letters
/// (43 characters, as they are).
fn given_hash(code: &str) -> Option<String> {
    let code = code.trim();
    if code.len() == 43 {
        return Some(mailed_hash(code));
    }
    let code = (code.len() <= 64).then(|| crate::joining::normal(code))?;
    (code.len() == MAIL_CODE_LENGTH).then(|| mailed_hash(&code))
}

/// A mailed invitation that is still good: not used, not out of time, its inviter still an owner and its list there.
pub struct MailedInvite {
    hash: String,
    space: String,
    list: Option<String>,
    role: String,
    /// Whom it was mailed to; none for one from before this was kept.
    pub email: Option<String>,
    pub inviter: String,
    pub place: String,
}

impl MailedInvite {
    pub fn kind(&self) -> &'static str {
        if self.list.is_some() { "list" } else { "space" }
    }

    pub fn role(&self) -> &str {
        &self.role
    }
}

pub fn mailed_invite(db: &Connection, code: &str) -> Result<MailedInvite> {
    let hash = given_hash(code).ok_or(Error::NotFound("invite"))?;
    db.query_row(
        "SELECT i.code_hash, i.space_id, i.list_id, i.role, i.email, u.name, COALESCE(l.name, s.name)
         FROM email_space_invites i
         JOIN spaces s ON s.id=i.space_id
         JOIN users u ON u.id=i.invited_by
         JOIN space_members m ON m.space_id=i.space_id AND m.user_id=i.invited_by AND m.role='owner'
         LEFT JOIN lists l ON l.id=i.list_id AND l.space_id=i.space_id AND l.deleted=0
         WHERE i.code_hash=? AND i.used_ms IS NULL AND i.expires_ms>? AND (i.list_id IS NULL OR l.id IS NOT NULL)",
        params![hash, now_ms()],
        |r| {
            Ok(MailedInvite {
                hash: r.get(0)?,
                space: r.get(1)?,
                list: r.get(2)?,
                role: r.get(3)?,
                email: r.get(4)?,
                inviter: r.get(5)?,
                place: r.get(6)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound("invite"))
}

/// Uses a mailed invitation up for the caller: the space they are in now (`board:<list>` for one list), and whether
/// they were not before.
pub fn claim_email_invite(db: &Connection, actor: &Actor, code: &str) -> Result<(String, bool)> {
    if !actor.write {
        return Err(Error::Scope);
    }
    let tx = db.unchecked_transaction()?;
    let invite = mailed_invite(&tx, code)?;
    let now = now_ms();
    let (place, new) = match &invite.list {
        None => {
            let new = tx.execute(
                "INSERT INTO space_members (space_id,user_id,role) VALUES (?,?,?)
                 ON CONFLICT(space_id,user_id) DO NOTHING",
                params![invite.space, actor.user_id, invite.role],
            )? > 0;
            (invite.space.clone(), new)
        }
        // In the whole space already.
        Some(_) if self::role(&tx, &actor.user_id, &invite.space)?.is_some() => (invite.space.clone(), false),
        Some(list) => {
            let new = list_role(&tx, &actor.user_id, list)?.is_none();
            if new {
                tx.execute(
                    "INSERT INTO board_access(id,list_id,user_id,invited_by,role,expires_ms,accepted)
                     SELECT ?1,list_id,?2,invited_by,role,expires_ms,1 FROM email_space_invites WHERE code_hash=?3
                     ON CONFLICT(list_id,user_id) DO UPDATE SET role=excluded.role,invited_by=excluded.invited_by,
                     accepted=1",
                    params![format!("board:{}", crate::random::id()), actor.user_id, invite.hash],
                )?;
            }
            (format!("board:{list}"), new)
        }
    };
    tx.execute(
        "UPDATE email_space_invites SET used_ms=? WHERE code_hash=?",
        params![now, invite.hash],
    )?;
    tx.commit()?;
    Ok((place, new))
}

/// Someone taken out of a space (or off one list): the invitations mailed to them before no longer let them in.
fn void_mailed_invites(db: &Connection, space: &str, list: Option<&str>, person: &str) -> Result<()> {
    db.execute(
        "UPDATE email_space_invites SET used_ms=?1 WHERE used_ms IS NULL AND space_id=?2
         AND (?3 IS NULL OR list_id=?3) AND email=(SELECT lower(email) FROM users WHERE id=?4)",
        params![now_ms(), space, list, person],
    )?;
    Ok(())
}

/// Takes a person out of a space (an owner does it, or they leave): the tasks that had them assigned, as they
/// are now.
pub fn remove_member(db: &Connection, actor: &Actor, space: &str, person: &str) -> Result<Vec<Task>> {
    if let Some(list) = space.strip_prefix("board:") {
        return remove_guest(db, actor, list, person);
    }
    if person != actor.user_id {
        owns(db, actor, space)?;
    } else {
        readable(db, actor, space, "space")?;
        if !actor.write {
            return Err(Error::Scope);
        }
    }
    let role = self::role(db, person, space)?.ok_or(Error::NotFound("member"))?;
    if role == Role::Owner && owners(db, space)? == 1 {
        return Err(invalid("person_id", "a space keeps at least one owner"));
    }
    if is_personal(db, space, person)? {
        return Err(invalid("person_id", "a person keeps their own space"));
    }
    void_mailed_invites(db, space, None, person)?;
    db.execute(
        "DELETE FROM space_members WHERE space_id = ? AND user_id = ?",
        params![space, person],
    )?;
    unassign(db, tasks_in_space(db, space)?.into_iter(), person)
}

/// A space of the person's own (made with them, with a default list) that they own.
fn is_personal(db: &Connection, space: &str, person: &str) -> Result<bool> {
    let defaults: i64 = db.query_row(
        "SELECT COUNT(*) FROM lists WHERE space_id = ? AND is_default = 1",
        [space],
        |row| row.get(0),
    )?;
    Ok(defaults > 0 && self::role(db, person, space)? == Some(Role::Owner))
}

fn tasks_in_space(db: &Connection, space: &str) -> Result<Vec<Task>> {
    let mut query = db.prepare("SELECT * FROM tasks WHERE space_id = ? AND deleted = 0")?;
    Ok(query.query_map([space], task_of)?.collect::<rusqlite::Result<_>>()?)
}

/// Everyone on this hub (to put in a space): `{id, name}`.
pub fn people(db: &Connection) -> Result<Vec<Value>> {
    let mut query = db.prepare("SELECT id, name FROM users ORDER BY created_ms, rowid")?;
    let rows = query.query_map([], |row| {
        Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The people `user` knows on a cloud hub: themselves and everyone in a space with them, `{id, name}`.
pub fn people_of(db: &Connection, user: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT id, name FROM users WHERE id = ?1 OR id IN \
         (SELECT b.user_id FROM space_members a JOIN space_members b ON b.space_id = a.space_id WHERE a.user_id = ?1) \
         ORDER BY created_ms, rowid",
    )?;
    let rows = query.query_map([user], |row| {
        Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// A person's own profile: name and e-mail

/// The longest name a person may give themselves.
pub const PERSON_NAME_MAX: usize = 40;

/// A person's name as they give it: trimmed, 1 to 40 characters, no control characters.
pub fn person_name(text: &str) -> Result<String> {
    let name = text.trim();
    let count = name.chars().count();
    if count == 0 || count > PERSON_NAME_MAX || name.chars().any(char::is_control) {
        return Err(invalid("name", "from 1 to 40 characters"));
    }
    Ok(name.to_string())
}

/// An e-mail address that passes a basic check, all in lower case; `None` if it does not.
pub fn clean_email(text: &str) -> Option<String> {
    invite_mail_address(text).map(|address| address.to_lowercase())
}

/// Who a person is, to themselves: `{person_id, name, email}` (the welcome's `me`).
pub fn me_wire(db: &Connection, person: &str) -> Result<Value> {
    let (name, email) = db
        .query_row("SELECT name, email FROM users WHERE id = ?", [person], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .optional()?
        .unwrap_or_default();
    Ok(json!({"person_id": person, "name": name, "email": email}))
}

/// The language of a person's e-mails, as their app last said: `None` when it never did.
pub fn person_lang(db: &Connection, person: &str) -> Result<Option<crate::letter::Lang>> {
    let kept: Option<String> = db
        .query_row("SELECT lang FROM users WHERE id = ?", [person], |row| row.get(0))
        .optional()?
        .flatten();
    Ok(kept.as_deref().and_then(crate::letter::Lang::parse))
}

/// Keeps `lang` as the language of a person's e-mails.
pub fn set_person_lang(db: &Connection, person: &str, lang: crate::letter::Lang) -> Result<()> {
    db.execute("UPDATE users SET lang = ? WHERE id = ?", params![lang.code(), person])?;
    Ok(())
}

/// The person whose e-mail this is (any case).
pub fn person_by_email(db: &Connection, email: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM users WHERE lower(email) = lower(?) LIMIT 1",
            [email],
            |row| row.get(0),
        )
        .optional()?)
}

/// Changes a person's name and e-mail (`None`: as it is; an e-mail of `""` removes it): who they are now. A name
/// or an address that does not pass is `invalid`; an address of someone else's is `EmailTaken`.
pub fn set_profile(db: &Connection, person: &str, name: Option<&str>, email: Option<&str>) -> Result<Value> {
    let name = name.map(person_name).transpose()?;
    let email = match email.map(str::trim) {
        None => None,
        Some("") => Some(None),
        Some(text) => Some(Some(
            clean_email(text).ok_or_else(|| invalid("email", "not an e-mail address"))?,
        )),
    };
    if user_name(db, person)?.is_none() {
        return Err(Error::NotFound("person"));
    }
    if let Some(Some(email)) = &email
        && person_by_email(db, email)?.is_some_and(|other| other != person)
    {
        return Err(Error::EmailTaken);
    }
    // The e-mail first: it is the one that may be refused, and then nothing has changed (no transaction of its own,
    // so it may run in a caller's).
    if let Some(email) = &email {
        db.execute("UPDATE users SET email = ? WHERE id = ?", params![email, person])
            .map_err(taken)?;
    }
    if let Some(name) = &name {
        db.execute("UPDATE users SET name = ? WHERE id = ?", params![name, person])?;
    }
    me_wire(db, person)
}

/// A unique index refusing the row: the e-mail is someone else's.
fn taken(error: rusqlite::Error) -> Error {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::ConstraintViolation) => Error::EmailTaken,
        _ => Error::Db(error),
    }
}

// Cloud accounts

/// A new cloud account: a person with this (verified) e-mail, a space and a list of their own, made in one go.
pub fn add_account(db: &Connection, name: &str, email: &str, time_zone: Option<&str>) -> Result<String> {
    let tx = db.unchecked_transaction()?;
    let (person, _, _) = add_user(&tx, name)?;
    tx.execute(
        "UPDATE users SET email = ?, created_via = 'signup', time_zone = ? WHERE id = ?",
        params![email, time_zone, person],
    )
    .map_err(taken)?;
    tx.commit()?;
    Ok(person)
}

/// An IANA time zone this hub knows (`Europe/Kyiv`).
pub fn valid_time_zone(name: &str) -> bool {
    name.len() <= 64 && jiff::tz::TimeZone::get(name).is_ok()
}

/// A person's own time zone, from their device. It is kept for when "today" becomes each person's; until then the
/// hub's clock counts.
pub fn set_time_zone(db: &Connection, person: &str, zone: &str) -> Result<()> {
    if !valid_time_zone(zone) {
        return Err(invalid("tz", "an IANA time zone"));
    }
    db.execute("UPDATE users SET time_zone = ? WHERE id = ?", params![zone, person])?;
    Ok(())
}

/// Whether the operator blocked the person (`users.disabled_ms`).
pub fn disabled(db: &Connection, person: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT disabled_ms IS NOT NULL FROM users WHERE id = ?",
            [person],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Whether the person owns the hub: its first person ("Owner"), or anyone with an owner device.
pub fn owns_hub(db: &Connection, person: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 WHERE ? = (SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1) \
             OR EXISTS (SELECT 1 FROM devices WHERE user_id = ?1 AND role = 'owner')",
            [person],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

// Invitations of new people: a code that brings a new person's first device in at once

/// A person invite lasts this long.
pub const PERSON_INVITE_MS: i64 = 7 * 24 * 3600 * 1000;

/// A pending person invite, as hub owners list it (never its code).
fn person_invite_wire(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>("id")?,
        "name": row.get::<_, String>("name")?,
        "email": row.get::<_, Option<String>>("email")?,
        "space_id": row.get::<_, Option<String>>("space_id")?,
        "space_name": row.get::<_, Option<String>>("space_name")?,
        "role": row.get::<_, String>("role")?,
        "invited_by": row.get::<_, String>("invited_by")?,
        "expires_ms": row.get::<_, i64>("expires_ms")?,
    }))
}

/// Who a new person will be, as an invite names them.
pub struct NewPerson {
    pub name: String,
    pub email: Option<String>,
    pub space: Option<String>,
    pub role: String,
}

/// Checks a person invite's fields as they came (`name`, `email`?, `space_id`?, `role`?) and whether `actor` may
/// make it: a hub owner's device, or (with `space_id`) the space's owner.
pub fn new_person(db: &Connection, actor: &Actor, hub_owner: bool, fields: &Object) -> Result<NewPerson> {
    let text = |key: &str| match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(invalid(key, "a string")),
    };
    let name = person_name(text("name")?.unwrap_or(""))?;
    let email = match text("email")?.map(str::trim) {
        None | Some("") => None,
        Some(email) => Some(clean_email(email).ok_or_else(|| invalid("email", "not an e-mail address"))?),
    };
    let space = text("space_id")?.filter(|space| !space.is_empty()).map(str::to_string);
    let role = text("role")?.unwrap_or("editor").to_string();
    if !matches!(role.as_str(), "editor" | "viewer") {
        return Err(invalid("role", "editor or viewer"));
    }
    match &space {
        Some(space) => owns(db, actor, space)?,
        None if !hub_owner => return Err(Error::Forbidden("only a hub owner invites people".into())),
        None => {}
    }
    if let Some(email) = &email
        && person_by_email(db, email)?.is_some()
    {
        return Err(Error::EmailTaken);
    }
    Ok(NewPerson {
        name,
        email,
        space,
        role,
    })
}

/// Keeps a person invite, found later by the SHA-256 of its proof: `{id, expires_ms}`.
pub fn add_person_invite(db: &Connection, actor: &Actor, new: &NewPerson, proof_hash: &str) -> Result<Value> {
    let now = now_ms();
    db.execute("DELETE FROM person_invites WHERE expires_ms <= ?", [now])?;
    let id = crate::random::id();
    let expires_ms = now + PERSON_INVITE_MS;
    db.execute(
        "INSERT INTO person_invites (id, proof_hash, name, email, space_id, role, invited_by, created_ms, expires_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            proof_hash,
            new.name,
            new.email,
            new.space,
            new.role,
            actor.user_id,
            now,
            expires_ms
        ],
    )?;
    Ok(json!({"id": id, "expires_ms": expires_ms}))
}

/// The pending person invites: all of them to a hub owner, else those the person made.
pub fn person_invites(db: &Connection, actor: &Actor, hub_owner: bool) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT i.*, s.name AS space_name FROM person_invites i LEFT JOIN spaces s ON s.id = i.space_id \
         WHERE i.expires_ms > ? AND (? OR i.invited_by = ?) ORDER BY i.created_ms, i.id",
    )?;
    Ok(query
        .query_map(params![now_ms(), hub_owner, actor.user_id], person_invite_wire)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Revokes a person invite: a hub owner any, anyone else only their own (others are not found).
pub fn revoke_person_invite(db: &Connection, actor: &Actor, hub_owner: bool, id: &str) -> Result<()> {
    let gone = db.execute(
        "DELETE FROM person_invites WHERE id = ? AND (? OR invited_by = ?)",
        params![id, hub_owner, actor.user_id],
    )?;
    if gone == 0 {
        return Err(Error::NotFound("invite"));
    }
    Ok(())
}

/// Uses up the live person invite whose proof hashes to `proof_hash`: the new person (with a space and a list of
/// their own, and their e-mail unless someone took it meanwhile), and the space it puts them in, if its inviter
/// still owns it. `None`: no such invite.
pub fn take_person_invite(db: &Connection, proof_hash: &str) -> Result<Option<(String, Option<String>)>> {
    let tx = db.unchecked_transaction()?;
    let found = tx
        .query_row(
            "SELECT id, name, email, space_id, role, invited_by FROM person_invites \
             WHERE proof_hash = ? AND expires_ms > ?",
            params![proof_hash, now_ms()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((id, name, email, space, role, by)) = found else {
        return Ok(None);
    };
    tx.execute("DELETE FROM person_invites WHERE id = ?", [&id])?;
    let (person, _, _) = add_user(&tx, &name)?;
    if let Some(email) = &email
        && person_by_email(&tx, email)?.is_none()
    {
        tx.execute("UPDATE users SET email = ? WHERE id = ?", params![email, person])?;
    }
    let space = match space {
        Some(space) if self::role(&tx, &by, &space)? == Some(Role::Owner) => {
            tx.execute(
                "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?) \
                 ON CONFLICT(space_id, user_id) DO NOTHING",
                params![space, person, role],
            )?;
            Some(space)
        }
        _ => None,
    };
    tx.commit()?;
    Ok(Some((person, space)))
}

// Lists

pub const COLUMNS_MAX: usize = 12;
pub const COLUMN_NAME_MAX: usize = 40;
pub const COLUMN_ID_MAX: usize = 64;

/// A board column of a list. Its tasks name it by `id` (`Task::column_id`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct List {
    pub id: String,
    pub space_id: String,
    pub name: String,
    pub position: i64,
    pub is_default: bool,
    pub updated_ms: i64,
    /// Its board columns, in display order (none: it has no board).
    pub columns: Vec<Column>,
}

impl List {
    pub fn wire(&self) -> Value {
        json!({"id": self.id, "space_id": self.space_id, "name": self.name, "position": self.position,
               "default": self.is_default, "updated_ms": self.updated_ms, "columns": self.columns_wire()})
    }

    /// `[{id, name}]`, in display order.
    pub fn columns_wire(&self) -> Value {
        Value::Array(
            self.columns
                .iter()
                .map(|column| json!({"id": column.id, "name": column.name}))
                .collect(),
        )
    }

    fn has_column(&self, id: &str) -> bool {
        self.columns.iter().any(|column| column.id == id)
    }
}

/// Columns as kept: each name trimmed and at most `COLUMN_NAME_MAX` characters (an empty one is dropped), each id
/// at most `COLUMN_ID_MAX` characters and once (a later column with the same id is dropped), a new id from the hub
/// for one with none, at most `COLUMNS_MAX`. Not a list: `None`.
pub fn clean_columns(value: &Value) -> Option<Vec<Column>> {
    let Value::Array(items) = value else {
        return None;
    };
    let mut kept: Vec<Column> = Vec::new();
    for item in items {
        let Some(item) = item.as_object() else { continue };
        let name = py::clean(
            item.get("name").and_then(Value::as_str).unwrap_or_default(),
            COLUMN_NAME_MAX,
        );
        if name.is_empty() {
            continue;
        }
        let id = py::clean(
            item.get("id").and_then(Value::as_str).unwrap_or_default(),
            COLUMN_ID_MAX,
        );
        let id = if id.is_empty() { crate::random::id() } else { id };
        if kept.iter().any(|column| column.id == id) {
            continue;
        }
        if kept.len() == COLUMNS_MAX {
            break;
        }
        kept.push(Column { id, name });
    }
    Some(kept)
}

/// Columns as the database keeps them (none, or not a list of them: none).
fn columns_of_text(text: Option<String>) -> Vec<Column> {
    let Some(Ok(Value::Array(items))) = text.map(|text| serde_json::from_str::<Value>(&text)) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            Some(Column {
                id: item.get("id")?.as_str()?.to_string(),
                name: item.get("name")?.as_str()?.to_string(),
            })
        })
        .collect()
}

fn list_of(row: &Row) -> rusqlite::Result<List> {
    Ok(List {
        id: row.get("id")?,
        space_id: row.get("space_id")?,
        name: row.get("name")?,
        position: row.get("position")?,
        is_default: row.get::<_, i64>("is_default")? != 0,
        updated_ms: row.get("updated_ms")?,
        columns: columns_of_text(text_column(row, "columns")?),
    })
}

/// Gives `list` the columns `columns` and moves the live tasks whose column is gone to the first column left (or
/// to none, with no column left), each bumped as a change: the tasks moved. The list itself is not written.
fn set_columns(db: &Connection, list: &mut List, columns: Vec<Column>) -> Result<Vec<Task>> {
    list.columns = columns;
    let first = list.columns.first().map(|column| column.id.clone());
    let mut moved = Vec::new();
    let mut query = db.prepare("SELECT * FROM tasks WHERE list_id = ? AND deleted = 0 AND column_id IS NOT NULL")?;
    let found: Vec<Task> = query.query_map([&list.id], task_of)?.collect::<rusqlite::Result<_>>()?;
    for mut task in found {
        if task.column_id.as_deref().is_some_and(|id| !list.has_column(id)) {
            task.column_id = first.clone();
            task.touched();
            save(db, &task)?;
            moved.push(task);
        }
    }
    Ok(moved)
}

fn write_columns(db: &Connection, list: &List) -> Result<()> {
    db.execute(
        "UPDATE lists SET columns = ? WHERE id = ?",
        params![list.columns_wire().to_string(), list.id],
    )?;
    Ok(())
}

/// A list changed: the list, and the tasks its change of columns moved to another column.
#[derive(Clone, Debug)]
pub struct ListChanged {
    pub list: List,
    pub moved: Vec<Task>,
}

/// Renames a list or gives it new columns (over the API): needs edit permission in its space. `columns` as
/// `clean_columns` keeps them.
pub fn update_list(
    db: &Connection,
    actor: &Actor,
    id: &str,
    name: Option<&str>,
    columns: Option<&Value>,
) -> Result<ListChanged> {
    let mut list = list_row(db, id)?.ok_or(Error::NotFound("list"))?;
    write_board(db, actor, &list.id)?;
    if let Some(name) = name {
        let name = py::clean(name, LIST_NAME_MAX);
        if name.is_empty() {
            return Err(invalid("name", "a name is needed"));
        }
        list.name = name;
    }
    let columns = columns
        .map(|value| clean_columns(value).ok_or_else(|| invalid("columns", "a list of {id, name}")))
        .transpose()?;
    let tx = db.unchecked_transaction()?;
    let moved = match columns {
        Some(columns) => set_columns(&tx, &mut list, columns)?,
        None => Vec::new(),
    };
    list.updated_ms = now_ms().max(list.updated_ms + 1);
    tx.execute(
        "UPDATE lists SET name = ?, updated_ms = ? WHERE id = ?",
        params![list.name, list.updated_ms, list.id],
    )?;
    write_columns(&tx, &list)?;
    tx.commit()?;
    Ok(ListChanged { list, moved })
}

fn list_row(db: &Connection, id: &str) -> Result<Option<List>> {
    Ok(db
        .query_row("SELECT * FROM lists WHERE id = ? AND deleted = 0", [id], list_of)
        .optional()?)
}

/// The lists a person sees, space by space.
pub fn lists_of(db: &Connection, user: &str) -> Result<Vec<List>> {
    let mut query = db.prepare(
        "SELECT l.*,m.space_id AS visible_space FROM lists l JOIN list_access m ON m.list_id=l.id JOIN spaces s ON s.id = l.space_id \
         WHERE m.user_id = ? AND l.deleted = 0 ORDER BY s.created_ms, s.rowid, l.position, l.created_ms, l.rowid",
    )?;
    Ok(query
        .query_map([user], |r| {
            let mut l = list_of(r)?;
            l.space_id = r.get("visible_space")?;
            Ok(l)
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Where a task goes when no list is named: the first list of the first space the person owns.
fn default_list(db: &Connection, user: &str) -> Result<List> {
    let found = db
        .query_row(
            "SELECT l.* FROM lists l JOIN space_members m ON m.space_id = l.space_id JOIN spaces s ON s.id = l.space_id \
             WHERE m.user_id = ? AND m.role IN ('owner', 'editor') AND l.deleted = 0 \
             ORDER BY m.role = 'owner' DESC, s.created_ms, l.is_default DESC, l.position, l.created_ms LIMIT 1",
            [user],
            list_of,
        )
        .optional()?;
    found.ok_or_else(|| invalid("list_id", "you have no list to put a task in"))
}

pub fn list_lists(db: &Connection, actor: &Actor) -> Result<Vec<Value>> {
    let spaces = spaces(db, &actor.user_id)?;
    let mut counts = db.prepare("SELECT COUNT(*) FROM tasks WHERE list_id = ? AND deleted = 0 AND done = 0")?;
    let mut out = Vec::new();
    for list in lists_of(db, &actor.user_id)? {
        let (space_name, role) = spaces
            .iter()
            .find(|(id, _, _)| *id == list.space_id)
            .map(|(_, name, role)| (name.clone(), *role))
            .unwrap_or((String::new(), Role::Viewer));
        let open: i64 = counts.query_row([&list.id], |row| row.get(0))?;
        out.push(json!({
            "id": list.id, "name": list.name, "space_id": list.space_id, "space_name": space_name,
            "role": role.name(), "default": list.is_default, "open_tasks": open, "columns": list.columns_wire(),
        }));
    }
    Ok(out)
}

pub fn create_list(db: &Connection, actor: &Actor, name: &str, space: Option<&str>) -> Result<List> {
    let name = py::clean(name, LIST_NAME_MAX);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    let space = match space {
        Some(space) => space.to_string(),
        None => default_list(db, &actor.user_id)?.space_id,
    };
    writable(db, actor, &space, "space")?;
    let now = now_ms();
    let position: i64 = db.query_row(
        "SELECT COALESCE(MAX(position), -1) + 1 FROM lists WHERE space_id = ?",
        [&space],
        |row| row.get(0),
    )?;
    let list = List {
        id: crate::random::id(),
        space_id: space,
        name,
        position,
        is_default: false,
        updated_ms: now,
        columns: Vec::new(),
    };
    db.execute(
        "INSERT INTO lists (id, space_id, name, position, is_default, created_ms, updated_ms) VALUES (?, ?, ?, ?, 0, ?, ?)",
        params![list.id, list.space_id, list.name, list.position, now, now],
    )?;
    Ok(list)
}

/// A list named exactly so (letter case aside) among those the caller sees.
pub fn list_named(db: &Connection, actor: &Actor, name: &str) -> Result<List> {
    let wanted = name.trim().to_lowercase();
    let mut found: Vec<List> = lists_of(db, &actor.user_id)?
        .into_iter()
        .filter(|list| list.name.to_lowercase() == wanted)
        .collect();
    match found.len() {
        0 => Err(invalid("list_name", format!("no list is named \"{}\"", name.trim()))),
        1 => Ok(found.remove(0)),
        _ => Err(invalid("list_name", "more than one list has this name: give list_id")),
    }
}

// Tasks

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub note: String,
    pub done: bool,
    pub done_at_ms: Option<i64>,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub list_id: String,
    pub space_id: String,
    pub created_by: String,
    /// The due date, and its time of day if it has one.
    pub due_date: Option<String>,
    pub due_time: Option<String>,
    /// The due date as one moment, for devices from before due dates (protocol 2's `due_ms`).
    pub due_ms: Option<i64>,
    /// The day it is planned for: "My day" on that date.
    pub plan_day: Option<String>,
    pub remind_at_ms: Option<i64>,
    /// `daily`, `weekly`, `monthly` or `yearly`: when it goes off it moves on to the next time.
    pub remind_repeat: Option<String>,
    pub remind_sent_ms: Option<i64>,
    /// To how many devices the reminder went out.
    pub remind_devices: Option<i64>,
    /// Who set the reminder: whom it rings for when nobody is assigned.
    pub remind_by: Option<String>,
    pub pinned: bool,
    pub tags: Vec<String>,
    /// `{id, title, done, position}` each, as `clean_subtasks` keeps them.
    pub subtasks: Vec<Value>,
    /// People of the task's space who may change it.
    pub assignees: Vec<String>,
    /// `{id, name, size, mime, created_ms, by}` each: kept by the hub, never put by a device.
    pub attachments: Vec<Value>,
    /// Its board column: one of its list's columns, else `None` (shown in the first one).
    pub column_id: Option<String>,
    pub version: i64,
}

fn int_column(row: &Row, name: &str) -> rusqlite::Result<Option<i64>> {
    Ok(match row.get_ref(name)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) => Some(value as i64),
        ValueRef::Text(text) => std::str::from_utf8(text).ok().and_then(py::parse_int),
        ValueRef::Blob(_) => None,
    })
}

fn text_column(row: &Row, name: &str) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(name)? {
        ValueRef::Null => None,
        ValueRef::Text(text) | ValueRef::Blob(text) => Some(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
    })
}

/// A JSON array kept as text (none, or not one: empty).
fn json_column(row: &Row, name: &str) -> rusqlite::Result<Vec<Value>> {
    Ok(match text_column(row, name)?.map(|text| serde_json::from_str(&text)) {
        Some(Ok(Value::Array(items))) => items,
        _ => Vec::new(),
    })
}

fn string_column(row: &Row, name: &str) -> rusqlite::Result<Vec<String>> {
    Ok(json_column(row, name)?
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect())
}

fn json_text(items: impl Into<Value>) -> String {
    items.into().to_string()
}

fn task_of(row: &Row) -> rusqlite::Result<Task> {
    let text = |name| text_column(row, name).map(Option::unwrap_or_default);
    Ok(Task {
        id: text("id")?,
        title: text("title")?,
        note: text("note")?,
        done: int_column(row, "done")?.unwrap_or(0) != 0,
        done_at_ms: int_column(row, "done_at_ms")?,
        created_ms: int_column(row, "created_ms")?.unwrap_or(0),
        updated_ms: int_column(row, "updated_ms")?.unwrap_or(0),
        list_id: text("list_id")?,
        space_id: text("space_id")?,
        created_by: text("created_by")?,
        due_date: text_column(row, "due_date")?,
        due_time: text_column(row, "due_time")?,
        due_ms: int_column(row, "due_ms")?,
        plan_day: text_column(row, "plan_day")?,
        remind_at_ms: int_column(row, "remind_at_ms")?,
        remind_repeat: text_column(row, "remind_repeat")?,
        remind_sent_ms: int_column(row, "remind_sent_ms")?,
        remind_devices: int_column(row, "remind_devices")?,
        remind_by: text_column(row, "remind_by")?,
        pinned: int_column(row, "pinned")?.unwrap_or(0) != 0,
        tags: string_column(row, "tags")?,
        subtasks: json_column(row, "subtasks")?,
        assignees: string_column(row, "assignees")?,
        attachments: json_column(row, "attachments")?,
        column_id: text_column(row, "column_id")?,
        version: int_column(row, "version")?.unwrap_or(1),
    })
}

/// A task kept (deleted or not), whoever may see it.
fn task_row(db: &Connection, id: &str) -> Result<Option<(Task, bool)>> {
    Ok(db
        .query_row("SELECT *, deleted AS gone FROM tasks WHERE id = ?", [id], |row| {
            Ok((task_of(row)?, int_column(row, "gone")?.unwrap_or(0) != 0))
        })
        .optional()?)
}

fn save(db: &Connection, task: &Task) -> Result<()> {
    db.execute(
        "INSERT INTO tasks (id, title, done, done_at_ms, created_ms, updated_ms, deleted, due_ms, list_id, space_id, \
         created_by, note, due_date, due_time, plan_day, remind_at_ms, remind_sent_ms, remind_devices, version, \
         remind_repeat, remind_by, pinned, tags, subtasks, assignees, attachments, column_id) \
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET \
         title = excluded.title, done = excluded.done, done_at_ms = excluded.done_at_ms, \
         updated_ms = excluded.updated_ms, deleted = 0, due_ms = excluded.due_ms, list_id = excluded.list_id, \
         space_id = excluded.space_id, note = excluded.note, due_date = excluded.due_date, \
         due_time = excluded.due_time, plan_day = excluded.plan_day, remind_at_ms = excluded.remind_at_ms, \
         remind_sent_ms = excluded.remind_sent_ms, remind_devices = excluded.remind_devices, version = excluded.version, \
         remind_repeat = excluded.remind_repeat, remind_by = excluded.remind_by, pinned = excluded.pinned, \
         tags = excluded.tags, subtasks = excluded.subtasks, assignees = excluded.assignees, \
         attachments = excluded.attachments, column_id = excluded.column_id",
        params![
            task.id,
            task.title,
            i64::from(task.done),
            task.done_at_ms,
            task.created_ms,
            task.updated_ms,
            task.due_ms,
            task.list_id,
            task.space_id,
            task.created_by,
            task.note,
            task.due_date,
            task.due_time,
            task.plan_day,
            task.remind_at_ms,
            task.remind_sent_ms,
            task.remind_devices,
            task.version,
            task.remind_repeat,
            task.remind_by,
            i64::from(task.pinned),
            json_text(task.tags.clone()),
            json_text(task.subtasks.clone()),
            json_text(task.assignees.clone()),
            json_text(task.attachments.clone()),
            task.column_id,
        ],
    )?;
    Ok(())
}

impl Task {
    /// As devices get it over the socket: protocol 2's fields first, then the Tasks screen's.
    pub fn wire(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "done": self.done,
            "done_at_ms": self.done_at_ms,
            "created_ms": self.created_ms,
            "updated_ms": self.updated_ms,
            "due_ms": self.due_ms,
            "list_id": self.list_id,
            "note": self.note,
            "due_date": self.due_date,
            "due_time": self.due_time,
            "plan_day": self.plan_day,
            "remind_at_ms": self.remind_at_ms,
            "remind_repeat": self.remind_repeat,
            "pinned": self.pinned,
            "tags": self.tags,
            "subtasks": self.subtasks,
            "assignee_ids": self.assignees,
            "attachments": self.attachments,
            "column_id": self.column_id,
            "version": self.version,
        })
    }

    /// As the API and MCP give it.
    pub fn api(&self, clock: &Clock) -> Value {
        let reminder = self.remind_at_ms.map(|at| {
            // A repeating one keeps what happened last time (`sent_at`, `devices`) while its next time waits.
            let waiting = self.remind_sent_ms.is_none_or(|sent| sent < at);
            let (state, note) = match (self.remind_sent_ms, self.remind_devices) {
                _ if waiting => (
                    "saved",
                    "The time is saved. At that time the hub sends a note to the devices online; it does not learn \
                     whether one was shown.",
                ),
                (Some(_), Some(count)) if count > 0 => (
                    "sent",
                    "The hub sent the note to the devices online at that time; it does not learn whether one was \
                     shown.",
                ),
                _ => ("missed", "No device was online when the time came."),
            };
            json!({"at": clock.show(at), "at_ms": at, "repeat": self.remind_repeat, "state": state,
                   "sent_at": self.remind_sent_ms.map(utc), "devices": self.remind_devices, "note": note})
        });
        json!({
            "id": self.id,
            "list_id": self.list_id,
            "space_id": self.space_id,
            "title": self.title,
            "note": self.note,
            "status": if self.done { "done" } else { "open" },
            "done_at": self.done_at_ms.map(utc),
            "due": self.due_date.as_ref().map(|date| json!({"date": date, "time": self.due_time})),
            "my_day": self.plan_day,
            "reminder": reminder,
            "pinned": self.pinned,
            "tags": self.tags,
            "subtasks": self.subtasks,
            "assignee_ids": self.assignees,
            "attachments": self.attachments,
            "column_id": self.column_id,
            "created_at": utc(self.created_ms),
            "updated_at": utc(self.updated_ms),
            "version": self.version,
        })
    }

    /// When the hub reminds of it: at its reminder, else at its due time (as before reminders were apart).
    pub fn remind_at(&self) -> Option<i64> {
        if self.done {
            return None;
        }
        self.remind_at_ms
            .or(if self.due_time.is_some() { self.due_ms } else { None })
    }

    fn touched(&mut self) {
        self.version += 1;
        self.updated_ms = now_ms().max(self.updated_ms + 1);
    }

    fn set_due(&mut self, clock: &Clock, date: Option<String>, time: Option<String>) {
        self.due_ms = date.as_deref().and_then(|date| clock.moment(date, time.as_deref()));
        self.due_date = date;
        self.due_time = time;
    }
}

/// A task the caller may see.
pub fn get_task(db: &Connection, actor: &Actor, id: &str) -> Result<Task> {
    match task_row(db, id)? {
        Some((task, false)) => {
            list_role(db, &actor.user_id, &task.list_id)?.ok_or(Error::NotFound("task"))?;
            Ok(task)
        }
        _ => Err(Error::NotFound("task")),
    }
}

/// Returns the caller's own planned tasks. Legacy days belong here only for a workspace
/// with a single member and a personal default list; shared legacy days stay unmodified.
pub fn personal_plan(db: &Connection, actor: &Actor) -> Result<Vec<(String, String)>> {
    let mut q = db.prepare(
        "WITH own AS (
            SELECT t.id, CASE WHEN p.task_id IS NOT NULL THEN p.day
                WHEN EXISTS (SELECT 1 FROM lists l WHERE l.space_id=t.space_id AND l.is_default=1)
                     AND NOT EXISTS (SELECT 1 FROM space_members o
                         WHERE o.space_id=t.space_id AND o.user_id<>m.user_id)
                THEN t.plan_day ELSE NULL END AS day
            FROM tasks t JOIN list_access m ON m.list_id=t.list_id AND m.user_id=?
            LEFT JOIN member_task_plan p ON p.task_id=t.id AND p.person_id=m.user_id
            WHERE t.deleted=0
         ) SELECT id, day FROM own WHERE day IS NOT NULL ORDER BY day,id",
    )?;
    let rows = q.query_map([&actor.user_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Planning is personal, even for a viewer of a shared task. A read-only token cannot write.
/// Keep a NULL row to explicitly override a legacy personal day without changing legacy clients.
pub fn set_personal_plan(db: &Connection, actor: &Actor, task_id: &str, day: Option<&str>) -> Result<()> {
    if !actor.write {
        return Err(Error::Scope);
    }
    get_task(db, actor, task_id)?;
    let day = day
        .map(|day| valid_date(day).ok_or_else(|| invalid("day", "expected a date YYYY-MM-DD")))
        .transpose()?;
    db.execute(
        "INSERT INTO member_task_plan (person_id,task_id,day) VALUES (?,?,?)
         ON CONFLICT(person_id,task_id) DO UPDATE SET day=excluded.day",
        params![actor.user_id, task_id, day],
    )?;
    Ok(())
}

fn task_to_change(db: &Connection, actor: &Actor, id: &str) -> Result<Task> {
    let task = get_task(db, actor, id)?;
    write_board(db, actor, &task.list_id)?;
    Ok(task)
}

/// Every task (not deleted) in the spaces a person is in, as devices get them when they connect.
pub fn tasks_of(db: &Connection, user: &str) -> Result<Vec<Task>> {
    db.execute(
        "DELETE FROM tasks WHERE deleted = 1 AND updated_ms < ?",
        [now_ms() - TOMBSTONE_MS],
    )?;
    let mut query = db.prepare(
        "SELECT t.*,m.space_id AS visible_space FROM tasks t JOIN list_access m ON m.list_id=t.list_id \
         WHERE m.user_id = ? AND t.deleted = 0 ORDER BY t.created_ms, t.rowid",
    )?;
    Ok(query
        .query_map([user], |r| {
            let mut t = task_of(r)?;
            t.space_id = r.get("visible_space")?;
            Ok(t)
        })?
        .collect::<rusqlite::Result<_>>()?)
}

// Finding tasks

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub list_id: Option<String>,
    /// Only those of this space (or `board:<list>`).
    pub space_id: Option<String>,
    /// `open` (the default), `done` (the default with `done_from` or `done_to`) or `all`.
    pub status: Option<String>,
    pub due_from: Option<String>,
    pub due_to: Option<String>,
    /// Done on or after, and on or before, these days here.
    pub done_from: Option<String>,
    pub done_to: Option<String>,
    /// Only those planned for this day ("My day").
    pub my_day: Option<String>,
    /// In the title or the note, letter case aside.
    pub text: Option<String>,
    /// Only those with this tag (letter case aside).
    pub tag: Option<String>,
    pub pinned: Option<bool>,
    /// Only those assigned to this person (`me`: the caller; `none`: to nobody).
    pub assignee: Option<String>,
    /// `created` (the default) or `due`.
    pub sort: Option<String>,
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

pub struct Page {
    pub tasks: Vec<Task>,
    pub next_cursor: Option<String>,
}

fn sort_key(task: &Task, sort: &str) -> String {
    match sort {
        "due" => format!(
            "{}|{}|{:020}|{}",
            task.due_date.as_deref().unwrap_or("9999-99-99"),
            task.due_time.as_deref().unwrap_or("99:99"),
            task.created_ms,
            task.id
        ),
        _ => format!("{:020}|{}", task.created_ms, task.id),
    }
}

pub fn list_tasks(db: &Connection, actor: &Actor, clock: &Clock, query: &Query) -> Result<Page> {
    let by_done = query.done_from.is_some() || query.done_to.is_some();
    let status = query.status.as_deref().unwrap_or(if by_done { "done" } else { "open" });
    if !["open", "done", "all"].contains(&status) {
        return Err(invalid("status", "open, done or all"));
    }
    let sort = query.sort.as_deref().unwrap_or("created");
    if !["created", "due"].contains(&sort) {
        return Err(invalid("sort", "created or due"));
    }
    let date = |field: &str, value: &Option<String>| -> Result<Option<String>> {
        value
            .as_deref()
            .map(|text| {
                clock
                    .parse_date(text)
                    .ok_or_else(|| invalid(field, "a date as YYYY-MM-DD"))
            })
            .transpose()
    };
    let (due_from, due_to, my_day) = (
        date("due_from", &query.due_from)?,
        date("due_to", &query.due_to)?,
        date("my_day", &query.my_day)?,
    );
    let (done_from, done_to) = (date("done_from", &query.done_from)?, date("done_to", &query.done_to)?);
    let limit = query.limit.unwrap_or(PAGE_DEFAULT);
    if !(1..=PAGE_MAX).contains(&limit) {
        return Err(invalid("limit", format!("from 1 to {PAGE_MAX}")));
    }
    let after = match &query.cursor {
        Some(cursor) => {
            let decoded = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, cursor)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .and_then(|text| text.split_once('\n').map(|(a, b)| (a.to_string(), b.to_string())));
            match decoded {
                Some((cursor_sort, key)) if cursor_sort == sort => Some(key),
                _ => return Err(invalid("cursor", "not a cursor from this listing")),
            }
        }
        None => None,
    };
    if let Some(list) = &query.list_id {
        let found = list_row(db, list)?.ok_or(Error::NotFound("list"))?;
        list_role(db, &actor.user_id, &found.id)?.ok_or(Error::NotFound("list"))?;
    }
    if let Some(space) = &query.space_id
        && !spaces(db, &actor.user_id)?.iter().any(|(id, _, _)| id == space)
    {
        return Err(Error::NotFound("space"));
    }
    let text = query
        .text
        .as_deref()
        .map(str::to_lowercase)
        .filter(|text| !text.is_empty());
    let mut found: Vec<(String, Task)> = tasks_of(db, &actor.user_id)?
        .into_iter()
        .filter(|task| query.list_id.as_ref().is_none_or(|list| *list == task.list_id))
        .filter(|task| query.space_id.as_ref().is_none_or(|space| *space == task.space_id))
        .filter(|task| {
            let day = || task.done_at_ms.filter(|_| task.done).and_then(|at| clock.split(at));
            !by_done
                || day().is_some_and(|(day, _)| {
                    done_from.as_ref().is_none_or(|from| day >= *from) && done_to.as_ref().is_none_or(|to| day <= *to)
                })
        })
        .filter(|task| match status {
            "open" => !task.done,
            "done" => task.done,
            _ => true,
        })
        .filter(|task| {
            due_from
                .as_ref()
                .is_none_or(|from| task.due_date.as_ref().is_some_and(|due| due >= from))
                && due_to
                    .as_ref()
                    .is_none_or(|to| task.due_date.as_ref().is_some_and(|due| due <= to))
        })
        .filter(|task| my_day.as_ref().is_none_or(|day| task.plan_day.as_ref() == Some(day)))
        .filter(|task| {
            query.tag.as_ref().is_none_or(|tag| {
                let tag = tag.trim().to_lowercase();
                task.tags.iter().any(|kept| kept.to_lowercase() == tag)
            })
        })
        .filter(|task| query.pinned.is_none_or(|pinned| task.pinned == pinned))
        .filter(|task| {
            query.assignee.as_ref().is_none_or(|person| {
                if person == "none" {
                    return task.assignees.is_empty();
                }
                let person = if person == "me" { &actor.user_id } else { person };
                task.assignees.contains(person)
            })
        })
        .filter(|task| {
            text.as_ref()
                .is_none_or(|text| task.title.to_lowercase().contains(text) || task.note.to_lowercase().contains(text))
        })
        .map(|task| (sort_key(&task, sort), task))
        .filter(|(key, _)| after.as_ref().is_none_or(|after| key > after))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let next_cursor = (found.len() > limit).then(|| {
        let key = &found[limit - 1].0;
        base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            format!("{sort}\n{key}"),
        )
    });
    found.truncate(limit);
    Ok(Page {
        tasks: found.into_iter().map(|(_, task)| task).collect(),
        next_cursor,
    })
}

// Changing tasks

/// What a new task is given. Dates as `YYYY-MM-DD` (or `today`, `tomorrow`), a time as `HH:MM`, the reminder
/// as a moment (see `Clock::parse_moment`).
#[derive(Clone, Debug, Default)]
pub struct NewTask {
    pub title: String,
    pub note: Option<String>,
    pub list_id: Option<String>,
    pub due_date: Option<String>,
    pub due_time: Option<String>,
    pub my_day: Option<String>,
    pub reminder_at: Option<String>,
    pub reminder_repeat: Option<String>,
    pub pinned: bool,
    pub tags: Option<Value>,
    pub subtasks: Option<Value>,
    pub assignees: Option<Value>,
    /// One of the list's columns.
    pub column_id: Option<String>,
}

impl NewTask {
    fn fingerprint(&self) -> String {
        let text = json!([
            self.title.trim(),
            self.note,
            self.list_id,
            self.due_date,
            self.due_time,
            self.my_day,
            self.reminder_at,
            self.reminder_repeat,
            self.pinned,
            self.tags,
            self.subtasks,
            self.assignees,
            self.column_id
        ])
        .to_string();
        hex::encode(sha256(&SHA256, text.as_bytes()))
    }
}

fn title(text: &str) -> Result<String> {
    let title = py::clean(text, TITLE_MAX + 1);
    if title.is_empty() {
        return Err(invalid("title", "a title is needed"));
    }
    if title.chars().count() > TITLE_MAX {
        return Err(invalid("title", format!("at most {TITLE_MAX} characters")));
    }
    Ok(title)
}

fn note(text: &str) -> Result<String> {
    let note = text.trim().to_string();
    if note.chars().count() > NOTE_MAX {
        return Err(invalid("note", format!("at most {NOTE_MAX} characters")));
    }
    Ok(note)
}

fn reminder(clock: &Clock, text: &str) -> Result<i64> {
    let at = clock.parse_moment(text).ok_or_else(|| {
        invalid(
            "reminder_at",
            "a moment as 2026-12-23T09:00 (the hub's time zone) or 2026-12-23T09:00:00+02:00",
        )
    })?;
    if at <= now_ms() {
        return Err(invalid("reminder_at", "this moment has passed"));
    }
    Ok(at)
}

/// What the caller is told: the task, and whether it was made now or given back from an earlier same request.
pub struct Created {
    pub task: Task,
    pub replayed: bool,
}

/// A new task. `key`: the caller's idempotency key; with none, the same request again within ten minutes (the
/// same title, list, dates and note) gives back the first task.
pub fn create_task(db: &Connection, actor: &Actor, clock: &Clock, new: &NewTask, key: Option<&str>) -> Result<Created> {
    let fingerprint = new.fingerprint();
    let (key, kept_for) = match key {
        Some(key) if key.is_empty() || key.len() > 200 => {
            return Err(invalid("idempotency_key", "from 1 to 200 characters"));
        }
        Some(key) => (format!("key:{key}"), KEY_KEPT_MS),
        None => (format!("same:{fingerprint}"), SAME_CREATE_MS),
    };
    let now = now_ms();
    db.execute("DELETE FROM idempotency WHERE created_ms < ?", [now - KEY_KEPT_MS])?;
    let earlier: Option<(String, String, i64)> = db
        .query_row(
            "SELECT fingerprint, task_id, created_ms FROM idempotency WHERE principal = ? AND key = ?",
            [&actor.principal, &key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((earlier_fingerprint, task_id, at)) = earlier {
        if at >= now - kept_for {
            if earlier_fingerprint != fingerprint {
                return Err(Error::KeyReused);
            }
            if let Ok(task) = get_task(db, actor, &task_id) {
                write_board(db, actor, &task.list_id)?;
                return Ok(Created { task, replayed: true });
            }
        }
        db.execute(
            "DELETE FROM idempotency WHERE principal = ? AND key = ?",
            [&actor.principal, &key],
        )?;
    }

    let title = title(&new.title)?;
    let note = note(new.note.as_deref().unwrap_or_default())?;
    let list = match &new.list_id {
        Some(id) => list_row(db, id)?.ok_or(Error::NotFound("list"))?,
        None => {
            if !actor.write {
                return Err(Error::Scope);
            }
            default_list(db, &actor.user_id)?
        }
    };
    write_board(db, actor, &list.id)?;
    let column_id = new
        .column_id
        .as_deref()
        .map(|id| column_field(db, &list.id, id))
        .transpose()?;
    let due_date = date_field(clock, "due_date", new.due_date.as_deref())?;
    let due_time = time_field(new.due_time.as_deref())?;
    if due_time.is_some() && due_date.is_none() {
        return Err(invalid("due_time", "a due time needs a due date"));
    }
    let plan_day = date_field(clock, "my_day", new.my_day.as_deref())?;
    let remind_at_ms = new
        .reminder_at
        .as_deref()
        .map(|text| reminder(clock, text))
        .transpose()?;
    let remind_repeat = repeat_field(new.reminder_repeat.as_deref())?;
    if remind_repeat.is_some() && remind_at_ms.is_none() {
        return Err(invalid("reminder_repeat", "a repeat needs reminder_at"));
    }
    let mut task = Task {
        id: crate::random::id(),
        title,
        note,
        created_ms: now,
        updated_ms: now,
        list_id: list.id.clone(),
        space_id: list.space_id.clone(),
        created_by: actor.user_id.clone(),
        plan_day,
        remind_by: remind_at_ms.map(|_| actor.user_id.clone()),
        remind_at_ms,
        remind_repeat,
        pinned: new.pinned,
        tags: new.tags.as_ref().map(tags_field).transpose()?.unwrap_or_default(),
        subtasks: new
            .subtasks
            .as_ref()
            .map(subtasks_field)
            .transpose()?
            .unwrap_or_default(),
        assignees: match &new.assignees {
            Some(value) => assignees_field(db, &list.id, value)?,
            None => Vec::new(),
        },
        column_id,
        version: 1,
        ..Task::default()
    };
    task.set_due(clock, due_date, due_time);
    save(db, &task)?;
    db.execute(
        "INSERT INTO idempotency (principal, key, fingerprint, task_id, created_ms) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(principal, key) DO UPDATE SET fingerprint = excluded.fingerprint, task_id = excluded.task_id, \
         created_ms = excluded.created_ms",
        params![actor.principal, key, fingerprint, task.id, now],
    )?;
    Ok(Created { task, replayed: false })
}

fn date_field(clock: &Clock, field: &str, value: Option<&str>) -> Result<Option<String>> {
    value
        .map(|text| {
            clock
                .parse_date(text)
                .ok_or_else(|| invalid(field, "a date as YYYY-MM-DD"))
        })
        .transpose()
}

fn time_field(value: Option<&str>) -> Result<Option<String>> {
    value
        .map(|text| valid_time(text).ok_or_else(|| invalid("due_time", "a time as HH:MM (24-hour clock)")))
        .transpose()
}

fn repeat_field(value: Option<&str>) -> Result<Option<String>> {
    value
        .map(|text| valid_repeat(text).ok_or_else(|| invalid("reminder_repeat", "daily, weekly, monthly or yearly")))
        .transpose()
}

/// `id`, if it is one of the columns of the list `list_id`.
fn column_field(db: &Connection, list_id: &str, id: &str) -> Result<String> {
    match list_row(db, list_id)? {
        Some(list) if list.has_column(id) => Ok(id.to_string()),
        _ => Err(invalid("column_id", "not a column of the task's list")),
    }
}

/// A field of a change: left as it is, cleared, or set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Change<T> {
    #[default]
    Keep,
    Clear,
    Set(T),
}

impl Change<String> {
    /// From a JSON object's `key`: missing keeps, `null` clears, a string sets; anything else is invalid.
    pub fn of(object: &Object, key: &str) -> Result<Change<String>> {
        match object.get(key) {
            None => Ok(Change::Keep),
            Some(Value::Null) => Ok(Change::Clear),
            Some(Value::String(text)) => Ok(Change::Set(text.clone())),
            Some(_) => Err(invalid(key, "a string or null")),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub title: Option<String>,
    pub note: Change<String>,
    pub list_id: Option<String>,
    pub due_date: Change<String>,
    pub due_time: Change<String>,
    pub my_day: Change<String>,
    pub reminder_at: Change<String>,
    pub reminder_repeat: Change<String>,
    pub pinned: Option<bool>,
    /// Each as given; `null` clears.
    pub tags: Option<Value>,
    pub subtasks: Option<Value>,
    pub assignees: Option<Value>,
    /// One of the list's columns; `null` clears.
    pub column_id: Change<String>,
}

pub struct Changed {
    pub task: Task,
    /// It was already so: nothing was written, nobody is told.
    pub same: bool,
    /// Its list moved it to another space: the devices of the old one are told it is gone there.
    pub left_space: Option<String>,
    pub left_list: Option<String>,
    /// People newly assigned to it: their devices get a note.
    pub assigned: Vec<String>,
    /// Who changed it.
    pub by: String,
}

impl Changed {
    /// `task` as it is after `before` (none: it is new), changed by `by`.
    pub fn of(before: Option<&Task>, task: Task, by: &str) -> Changed {
        let left_space = before
            .filter(|before| before.space_id != task.space_id)
            .map(|before| before.space_id.clone());
        let assigned = task
            .assignees
            .iter()
            .filter(|person| before.is_none_or(|before| !before.assignees.contains(person)) && *person != by)
            .cloned()
            .collect();
        Changed {
            left_list: before.filter(|b| b.list_id != task.list_id).map(|b| b.list_id.clone()),
            task,
            same: false,
            left_space,
            assigned,
            by: by.into(),
        }
    }
}

fn finish(db: &Connection, actor: &Actor, before: &Task, mut task: Task) -> Result<Changed> {
    if task == *before {
        let mut changed = Changed::of(Some(before), task, &actor.user_id);
        changed.same = true;
        changed.assigned.clear();
        return Ok(changed);
    }
    task.assignees = keep_assignees(db, &task.list_id, &task.assignees)?;
    task.touched();
    save(db, &task)?;
    Ok(Changed::of(Some(before), task, &actor.user_id))
}

/// Of `people`, those who may change tasks in `list` (each once, at most `ASSIGNEES_MAX`).
fn keep_assignees(db: &Connection, list: &str, people: &[String]) -> Result<Vec<String>> {
    let mut kept: Vec<String> = Vec::new();
    for person in people {
        if kept.len() < ASSIGNEES_MAX
            && !kept.contains(person)
            && list_role(db, person, list)?.is_some_and(Role::writes)
        {
            kept.push(person.clone());
        }
    }
    Ok(kept)
}

/// Tags as kept: trimmed, at most `TAG_MAX` characters, none empty or twice (letter case aside), at most
/// `TAGS_MAX`. Null: none. Not a list: `None`.
pub fn clean_tags(value: &Value) -> Option<Vec<String>> {
    let items = match value {
        Value::Null => return Some(Vec::new()),
        Value::Array(items) => items,
        _ => return None,
    };
    let mut tags: Vec<String> = Vec::new();
    for tag in items
        .iter()
        .filter_map(Value::as_str)
        .map(|text| py::clean(text, TAG_MAX))
    {
        let lower = tag.to_lowercase();
        if !tag.is_empty() && tags.len() < TAGS_MAX && !tags.iter().any(|kept| kept.to_lowercase() == lower) {
            tags.push(tag);
        }
    }
    Some(tags)
}

/// Subtasks as kept: `{id, title, done, position}`, each with an id (the client's) and a title, each id once, at
/// most `SUBTASKS_MAX`. Null: none. Not a list: `None`.
pub fn clean_subtasks(value: &Value) -> Option<Vec<Value>> {
    let items = match value {
        Value::Null => return Some(Vec::new()),
        Value::Array(items) => items,
        _ => return None,
    };
    let mut kept: Vec<Value> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(item) = item.as_object() else { continue };
        let id = py::cut(&py::text_of(item, "id", ""), 64);
        let title = py::clean(&py::text_of(item, "title", ""), TITLE_MAX);
        if id.is_empty() || title.is_empty() || kept.iter().any(|sub| sub["id"] == id.as_str()) {
            continue;
        }
        if kept.len() == SUBTASKS_MAX {
            break;
        }
        let position = py::int(item.get("position")).unwrap_or(index as i64);
        kept.push(json!({"id": id, "title": title, "done": py::truthy_of(item, "done"), "position": position}));
    }
    Some(kept)
}

fn tags_field(value: &Value) -> Result<Vec<String>> {
    clean_tags(value).ok_or_else(|| invalid("tags", "a list of texts, or null"))
}

fn subtasks_field(value: &Value) -> Result<Vec<Value>> {
    clean_subtasks(value).ok_or_else(|| invalid("subtasks", "a list of {id, title, done, position}, or null"))
}

/// People to assign, each of whom must be able to change tasks in `space`.
fn assignees_field(db: &Connection, list: &str, value: &Value) -> Result<Vec<String>> {
    let people = person_ids(value).ok_or_else(|| invalid("assignee_ids", "a list of person ids, or null"))?;
    let kept = keep_assignees(db, list, &people)?;
    match people.iter().find(|person| !kept.contains(person)) {
        Some(person) if kept.len() < ASSIGNEES_MAX => Err(invalid(
            "assignee_ids",
            format!("{person} is not a person who may change tasks in this list"),
        )),
        Some(_) => Err(invalid("assignee_ids", format!("at most {ASSIGNEES_MAX}"))),
        None => Ok(kept),
    }
}

/// Person ids as given (strings only). Null: none. Not a list: `None`.
pub fn person_ids(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::Array(items) => Some(items.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        _ => None,
    }
}

pub fn update_task(
    db: &Connection,
    actor: &Actor,
    clock: &Clock,
    id: &str,
    patch: &Patch,
    expected_version: Option<i64>,
) -> Result<Changed> {
    let before = task_to_change(db, actor, id)?;
    if expected_version.is_some_and(|version| version != before.version) {
        return Err(Error::Conflict(Box::new(before)));
    }
    let mut task = before.clone();
    if let Some(text) = &patch.title {
        task.title = title(text)?;
    }
    match &patch.note {
        Change::Keep => {}
        Change::Clear => task.note.clear(),
        Change::Set(text) => task.note = note(text)?,
    }
    if let Some(list_id) = &patch.list_id {
        let list = list_row(db, list_id)?.ok_or(Error::NotFound("list"))?;
        write_board(db, actor, &list.id)?;
        task.list_id = list.id;
        task.space_id = list.space_id;
        if task.list_id != before.list_id {
            task.column_id = None;
        }
    }
    let date = match &patch.due_date {
        Change::Keep => task.due_date.clone(),
        Change::Clear => None,
        Change::Set(text) => date_field(clock, "due_date", Some(text))?,
    };
    let time = match &patch.due_time {
        Change::Keep if date.is_none() => None,
        Change::Keep => task.due_time.clone(),
        Change::Clear => None,
        Change::Set(text) => time_field(Some(text))?,
    };
    if time.is_some() && date.is_none() {
        return Err(invalid("due_time", "a due time needs a due date"));
    }
    if (date.clone(), time.clone()) != (task.due_date.clone(), task.due_time.clone()) {
        task.set_due(clock, date, time);
    }
    match &patch.my_day {
        Change::Keep => {}
        Change::Clear => task.plan_day = None,
        Change::Set(text) => task.plan_day = date_field(clock, "my_day", Some(text))?,
    }
    match &patch.reminder_at {
        Change::Keep => {}
        Change::Clear => clear_reminder(&mut task),
        Change::Set(text) => set_reminder_at(&mut task, reminder(clock, text)?, &actor.user_id),
    }
    match &patch.reminder_repeat {
        Change::Keep => {}
        Change::Clear => task.remind_repeat = None,
        Change::Set(text) => task.remind_repeat = repeat_field(Some(text))?,
    }
    if task.remind_repeat.is_some() && task.remind_at_ms.is_none() {
        return Err(invalid("reminder_repeat", "a repeat needs a reminder"));
    }
    if let Some(pinned) = patch.pinned {
        task.pinned = pinned;
    }
    if let Some(tags) = &patch.tags {
        task.tags = tags_field(tags)?;
    }
    if let Some(subtasks) = &patch.subtasks {
        task.subtasks = subtasks_field(subtasks)?;
    }
    if let Some(assignees) = &patch.assignees {
        task.assignees = assignees_field(db, &task.list_id, assignees)?;
    }
    match &patch.column_id {
        Change::Keep => {}
        Change::Clear => task.column_id = None,
        Change::Set(id) => task.column_id = Some(column_field(db, &task.list_id, id)?),
    }
    finish(db, actor, &before, task)
}

fn clear_reminder(task: &mut Task) {
    task.remind_at_ms = None;
    task.remind_by = None;
    task.remind_repeat = None;
    task.remind_sent_ms = None;
    task.remind_devices = None;
}

fn set_reminder_at(task: &mut Task, at: i64, by: &str) {
    if task.remind_at_ms != Some(at) {
        task.remind_at_ms = Some(at);
        task.remind_by = Some(by.into());
        task.remind_sent_ms = None;
        task.remind_devices = None;
    }
}

/// Marks it done or open again (already so: nothing changes).
pub fn set_done(db: &Connection, actor: &Actor, id: &str, done: bool) -> Result<Changed> {
    let before = task_to_change(db, actor, id)?;
    let mut task = before.clone();
    if task.done != done {
        task.done = done;
        task.done_at_ms = done.then(now_ms);
    }
    finish(db, actor, &before, task)
}

/// Plans it for a day ("My day" on that date), or for none.
pub fn set_my_day(db: &Connection, actor: &Actor, clock: &Clock, id: &str, day: Option<&str>) -> Result<Changed> {
    let before = task_to_change(db, actor, id)?;
    let mut task = before.clone();
    task.plan_day = date_field(clock, "date", day)?;
    finish(db, actor, &before, task)
}

/// Sets its reminder to a moment, or takes it away (and its repeat with it). `repeat` left as it is keeps the one it has.
pub fn set_reminder(
    db: &Connection,
    actor: &Actor,
    clock: &Clock,
    id: &str,
    at: Option<&str>,
    repeat: &Change<String>,
) -> Result<Changed> {
    let before = task_to_change(db, actor, id)?;
    let mut task = before.clone();
    match at {
        Some(text) => set_reminder_at(
            &mut task,
            reminder(clock, text).map_err(|_| {
                invalid(
                    "at",
                    "a future moment as 2026-12-23T09:00 (the hub's time zone) or with an offset",
                )
            })?,
            &actor.user_id,
        ),
        None => clear_reminder(&mut task),
    }
    if at.is_some() {
        match repeat {
            Change::Keep => {}
            Change::Clear => task.remind_repeat = None,
            Change::Set(text) => task.remind_repeat = repeat_field(Some(text))?,
        }
    }
    finish(db, actor, &before, task)
}

/// The reminder due at `at` went out, at `now`, to `devices` devices. A repeating one moves on to its next time
/// after `now` (the due date stays as it is): the task as it is then, for the devices to be told.
pub fn reminded(
    db: &Connection,
    clock: &Clock,
    task: &Task,
    at: i64,
    now: i64,
    devices: usize,
) -> Result<Option<Task>> {
    if task.remind_at_ms != Some(at) {
        // Reminded at its due time: nothing is kept.
        return Ok(None);
    }
    let next = task
        .remind_repeat
        .as_deref()
        .and_then(|repeat| clock.next(at, repeat, now));
    let Some(next) = next else {
        db.execute(
            "UPDATE tasks SET remind_sent_ms = ?, remind_devices = ? WHERE id = ? AND remind_at_ms = ?",
            params![now, devices as i64, task.id, at],
        )?;
        return Ok(None);
    };
    let mut task = task.clone();
    task.remind_at_ms = Some(next);
    task.remind_sent_ms = Some(now);
    task.remind_devices = Some(devices as i64);
    task.touched();
    save(db, &task)?;
    Ok(Some(task))
}

/// Whom a task's reminder rings for: its assignees; with none, whoever set the reminder (for a reminder at the due
/// time: whoever made the task); if they have left the space, all its people.
pub fn reminded_people(db: &Connection, task: &Task) -> Result<Vec<String>> {
    let members = members(db, &format!("board:{}", task.list_id))?;
    let assigned: Vec<String> = task
        .assignees
        .iter()
        .filter(|person| members.contains(person))
        .cloned()
        .collect();
    if !assigned.is_empty() {
        return Ok(assigned);
    }
    let setter = if task.remind_at_ms.is_some() {
        task.remind_by.as_ref()
    } else {
        Some(&task.created_by)
    };
    Ok(match setter {
        Some(person) if members.contains(person) => vec![person.clone()],
        _ => members,
    })
}

/// Open tasks to be reminded of after `after`, the soonest first.
pub fn reminders_after(db: &Connection, after: i64) -> Result<Vec<(i64, Task)>> {
    let mut query = db.prepare(
        "SELECT * FROM tasks WHERE deleted = 0 AND done = 0 AND \
         (remind_at_ms > ?1 OR (remind_at_ms IS NULL AND due_ms > ?1 AND (due_time IS NOT NULL OR due_date IS NULL)))",
    )?;
    let mut found: Vec<(i64, Task)> = query
        .query_map([after], task_of)?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|task| {
            // A due moment from before due dates (no due_date kept) reminds as it did.
            let at = task
                .remind_at()
                .or(if task.due_date.is_none() { task.due_ms } else { None })?;
            (at > after).then_some((at, task))
        })
        .collect();
    found.sort_by_key(|(at, _)| *at);
    Ok(found)
}

// The devices' sync (protocol 2's `task` put and delete)

/// A put from a device of `user`: kept if it is newer than what is kept and the person may change it there.
/// Fields it does not carry stay as they are (a device from before lists keeps a task's list, note and day).
pub fn device_put(db: &Connection, user: &str, clock: &Clock, put: &Object) -> Result<Option<Changed>> {
    let id = py::cut(&py::text_of(put, "id", ""), 64);
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM retired_objects WHERE kind='task' AND id=?)",
        [&id],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let title = py::clean(&py::text_of(put, "title", ""), TITLE_MAX);
    if id.is_empty() || title.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    let updated = py::int_or(put, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
    let actor = Actor {
        user_id: user.into(),
        write: true,
        principal: String::new(),
    };
    let before = match task_row(db, &id)? {
        Some((task, _)) => {
            // Someone else's task (or one this person only views): not theirs to change, and not told why.
            if list_role(db, user, &task.list_id)?.is_none_or(|role| !role.writes()) {
                return Ok(None);
            }
            if task.updated_ms >= updated {
                return Ok(None);
            }
            Some(task)
        }
        None => None,
    };
    let mut task = match &before {
        Some(task) => task.clone(),
        None => {
            let list = default_list(db, user)?;
            Task {
                id: id.clone(),
                created_ms: py::int_or(put, "created_ms", updated),
                list_id: list.id,
                space_id: list.space_id,
                created_by: user.into(),
                version: 0,
                ..Task::default()
            }
        }
    };
    task.title = title;
    if put.contains_key("done") {
        task.done = py::truthy_of(put, "done");
        task.done_at_ms = if task.done {
            py::int(put.get("done_at_ms"))
        } else {
            None
        };
    }
    if let Some(Value::String(note)) = put.get("note") {
        task.note = py::cut(note.trim(), NOTE_MAX);
    }
    // A disconnected device may have missed removal of the destination. Do not
    // silently put its data in a personal list or edit the previous workspace.
    if let Some(target) = put.get("list_id").filter(|v| !v.is_null()) {
        let Some(list_id) = target.as_str() else {
            return Ok(None);
        };
        if !list_id.is_empty() && list_id != task.list_id {
            let Some(list) = list_row(db, list_id)? else {
                return Ok(None);
            };
            if write_board(db, &actor, &list.id).is_err() {
                return Ok(None);
            }
            task.list_id = list.id;
            task.space_id = list.space_id;
            // Its column was one of the old list's.
            task.column_id = None;
        }
    }
    if put.contains_key("column_id") {
        // One of its list's columns, else none.
        let wanted = put.get("column_id").and_then(Value::as_str);
        task.column_id = match (wanted, list_row(db, &task.list_id)?) {
            (Some(id), Some(list)) if list.has_column(id) => Some(id.to_string()),
            _ => None,
        };
    }
    if put.contains_key("due_date") {
        // A device of the Tasks screen: the date and time as they are.
        let date = put.get("due_date").and_then(Value::as_str).and_then(valid_date);
        let time = date
            .as_ref()
            .and(put.get("due_time").and_then(Value::as_str).and_then(valid_time));
        task.set_due(clock, date, time);
    } else if put.contains_key("due_ms") {
        // A device from before due dates: only its moment, kept as a date and time here unless it is the same.
        let due = py::int(put.get("due_ms")).filter(|due| *due > 0);
        if due != task.due_ms {
            match due.and_then(|due| clock.split(due)) {
                Some((date, time)) => {
                    task.due_date = Some(date);
                    task.due_time = Some(time);
                    task.due_ms = due;
                }
                None => task.set_due(clock, None, None),
            }
        }
    }
    if put.contains_key("plan_day") {
        task.plan_day = put.get("plan_day").and_then(Value::as_str).and_then(valid_date);
    }
    if put.contains_key("remind_at_ms") {
        match py::int(put.get("remind_at_ms")).filter(|at| *at > 0) {
            Some(at) => set_reminder_at(&mut task, at, user),
            None => clear_reminder(&mut task),
        }
    }
    if put.contains_key("remind_repeat") {
        match put.get("remind_repeat").and_then(Value::as_str) {
            Some(text) => {
                if let Some(repeat) = valid_repeat(text) {
                    task.remind_repeat = Some(repeat);
                }
            }
            None => task.remind_repeat = None,
        }
    }
    if task.remind_at_ms.is_none() {
        task.remind_repeat = None;
    }
    if let Some(pinned) = put.get("pinned") {
        task.pinned = py::truthy(pinned);
    }
    if let Some(tags) = put.get("tags").and_then(clean_tags) {
        task.tags = tags;
    }
    if let Some(subtasks) = put.get("subtasks").and_then(clean_subtasks) {
        task.subtasks = subtasks;
    }
    if let Some(people) = put.get("assignee_ids").and_then(person_ids) {
        task.assignees = people;
    }
    // Those who may not change tasks here (any more) are dropped without a word.
    task.assignees = keep_assignees(db, &task.list_id, &task.assignees)?;
    task.version += 1;
    task.updated_ms = updated;
    save(db, &task)?;
    Ok(Some(Changed::of(before.as_ref(), task, user)))
}

/// Deletes a task for everyone who sees it: the space it was in, and when.
pub fn delete_task(db: &Connection, actor: &Actor, id: &str) -> Result<(String, i64)> {
    let task = task_to_change(db, actor, id)?;
    // Newer than any copy a device may still send.
    let updated = now_ms().max(task.updated_ms + 1);
    db.execute(
        "UPDATE tasks SET deleted = 1, updated_ms = ?, version = version + 1 WHERE id = ?",
        params![updated, id],
    )?;
    Ok((task.space_id, updated))
}

/// A delete from a device of `user`: the space the task was in, if it was deleted.
pub fn device_delete(db: &Connection, user: &str, id: &str, updated: i64) -> Result<Option<String>> {
    let updated = updated.min(now_ms() + CLOCK_AHEAD_MS);
    let Some((task, _)) = task_row(db, id)? else {
        return Ok(None);
    };
    if list_role(db, user, &task.list_id)?.is_none_or(|role| !role.writes()) || task.updated_ms >= updated {
        return Ok(None);
    }
    db.execute(
        "UPDATE tasks SET deleted = 1, updated_ms = ?, version = version + 1 WHERE id = ?",
        params![updated, id],
    )?;
    Ok(Some(task.space_id))
}

/// A list made or renamed on a device of `user` (the device makes its id): kept if it is newer than what is kept
/// and the person may change lists there. A new one goes to the space of their default list if
/// `space_id` is missing or null, to `space_id` if it is theirs to change, and is dropped otherwise. With a
/// `columns` array its columns become those (`clean_columns`), and the tasks of a column that is gone move to the
/// first one left; without one (or with something else) they stay as they are.
pub fn device_list_put(db: &Connection, user: &str, put: &Object) -> Result<Option<ListChanged>> {
    let id = py::cut(&py::text_of(put, "id", ""), 64);
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM retired_objects WHERE kind='list' AND id=?)",
        [&id],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let name = py::clean(&py::text_of(put, "name", ""), LIST_NAME_MAX);
    if id.is_empty() || name.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    let updated = py::int_or(put, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
    let position = py::int(put.get("position"));
    let columns = put.get("columns").and_then(clean_columns);
    let writes = |space: &str| -> Result<bool> { Ok(role(db, user, space)?.is_some_and(|role| role.writes())) };
    let kept = db
        .query_row("SELECT *, deleted AS gone FROM lists WHERE id = ?", [&id], |row| {
            Ok((list_of(row)?, row.get::<_, i64>("gone")? != 0))
        })
        .optional()?;
    if let Some((mut list, gone)) = kept {
        // Someone else's list, one only viewed, a deleted one, or an older change: dropped, and not told why.
        if gone
            || !list_role(db, user, &list.id)?.is_some_and(Role::writes)
            || list.updated_ms >= updated
            || put.get("space_id").is_some_and(|space| {
                !space.is_null()
                    && space.as_str() != Some(list.space_id.as_str())
                    && space.as_str() != Some(&format!("board:{}", list.id))
            })
        {
            return Ok(None);
        }
        list.name = name;
        list.position = position.unwrap_or(list.position);
        list.updated_ms = updated;
        let tx = db.unchecked_transaction()?;
        let moved = match columns {
            Some(columns) => set_columns(&tx, &mut list, columns)?,
            None => Vec::new(),
        };
        tx.execute(
            "UPDATE lists SET name = ?, position = ?, updated_ms = ? WHERE id = ?",
            params![list.name, list.position, list.updated_ms, list.id],
        )?;
        write_columns(&tx, &list)?;
        tx.commit()?;
        return Ok(Some(ListChanged { list, moved }));
    }
    let space = match put.get("space_id") {
        // Missing or null (what phones send for a list made on them): the person's default space.
        None | Some(Value::Null) => default_list(db, user)?.space_id,
        Some(Value::String(space)) if writes(space)? => space.clone(),
        Some(_) => return Ok(None),
    };
    let position = match position {
        Some(position) => position,
        None => db.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM lists WHERE space_id = ?",
            [&space],
            |row| row.get(0),
        )?,
    };
    let list = List {
        id,
        space_id: space,
        name,
        position,
        is_default: false,
        updated_ms: updated,
        columns: columns.unwrap_or_default(),
    };
    db.execute(
        "INSERT INTO lists (id, space_id, name, position, is_default, created_ms, updated_ms, columns) \
         VALUES (?, ?, ?, ?, 0, ?, ?, ?)",
        params![
            list.id,
            list.space_id,
            list.name,
            list.position,
            now,
            list.updated_ms,
            list.columns_wire().to_string()
        ],
    )?;
    Ok(Some(ListChanged {
        list,
        moved: Vec::new(),
    }))
}

/// A list deleted, with what went with it: for the devices of its space, and the attachments' files to remove.
#[derive(Clone, Debug)]
pub struct DeletedList {
    pub id: String,
    pub space_id: String,
    pub updated_ms: i64,
    /// Its tasks that were not deleted yet, with their tombstones' `updated_ms`.
    pub tasks: Vec<(String, i64)>,
    pub attachments: Vec<String>,
    pub board_guests: Vec<String>,
}

/// Deletes a list and its tasks (their comments, attachments and personal plan entries too), in one transaction,
/// keeping only retired identifiers. `None`, and nothing done, if there is no such list for the caller
/// (deleted already, never there, or in a space they are not in: told apart from none of these) or the delete is
/// not newer than the list's last change. Viewers are forbidden; a person's default list is `Error::DefaultList`.
pub fn delete_list(db: &Connection, actor: &Actor, id: &str, updated: i64) -> Result<Option<DeletedList>> {
    let updated = updated.min(now_ms() + CLOCK_AHEAD_MS);
    let kept: Option<(String, bool, i64)> = db
        .query_row(
            "SELECT space_id, is_default, updated_ms FROM lists WHERE id = ? AND deleted = 0",
            [id],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?)),
        )
        .optional()?;
    let Some((space, is_default, list_updated)) = kept else {
        return Ok(None);
    };
    let Some(role) = role(db, &actor.user_id, &space)? else {
        return Ok(None);
    };
    if !actor.write {
        return Err(Error::Scope);
    }
    if !role.writes() {
        return Err(Error::Forbidden("you only view this list's space".into()));
    }
    if is_default {
        return Err(Error::DefaultList);
    }
    if updated <= list_updated {
        return Ok(None);
    }
    let tx = db.unchecked_transaction()?;
    let gone = erase_list(&tx, id, space, updated)?;
    tx.commit()?;
    Ok(Some(gone))
}

fn erase_list(tx: &Connection, id: &str, space: String, updated: i64) -> Result<DeletedList> {
    let board_guests = guests(tx, id)?;
    tx.execute("INSERT OR IGNORE INTO pending_file_removal SELECT id FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE list_id=?)",[id])?;
    let live: Vec<String> = {
        let mut query = tx.prepare("SELECT id FROM tasks WHERE list_id = ? AND deleted = 0")?;
        query
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    // A tombstone newer than any copy a device may still send, as for a task deleted on its own.
    tx.execute(
        "UPDATE tasks SET deleted = 1, updated_ms = MAX(updated_ms + 1, ?1), version = version + 1
          WHERE list_id = ?2 AND deleted = 0",
        params![updated, id],
    )?;
    let mut tasks = Vec::with_capacity(live.len());
    for task in live {
        let at: i64 = tx.query_row("SELECT updated_ms FROM tasks WHERE id = ?", [&task], |row| row.get(0))?;
        tasks.push((task, at));
    }
    let attachments = {
        let mut query =
            tx.prepare("SELECT id FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE list_id = ?)")?;
        query
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?
    };
    tx.execute(
        "DELETE FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE list_id = ?)",
        [id],
    )?;
    // Offline clients can replay puts. Keep only identifiers, never the deleted content.
    tx.execute(
        "INSERT OR IGNORE INTO retired_objects SELECT 'task',id FROM tasks WHERE list_id=?",
        [id],
    )?;
    tx.execute("INSERT OR IGNORE INTO retired_objects VALUES('list',?)", [id])?;
    tx.execute(
        "DELETE FROM comments WHERE task_id IN (SELECT id FROM tasks WHERE list_id=?)",
        [id],
    )?;
    tx.execute("DELETE FROM tasks WHERE list_id=?", [id])?;
    tx.execute("DELETE FROM lists WHERE id=?", [id])?;
    Ok(DeletedList {
        board_guests,
        id: id.to_string(),
        space_id: space,
        updated_ms: updated,
        tasks,
        attachments,
    })
}

// Attachments: files on a task, kept by the hub (the bytes in its data folder, under the attachment's id)

pub const ATTACHMENT_MAX: u64 = 25 * 1024 * 1024;
pub const TASK_ATTACHMENTS_MAX: u64 = 100 * 1024 * 1024;
pub const ATTACHMENTS_TOTAL: u64 = 2 * 1024 * 1024 * 1024;

/// How much more may be put on the task by `user` (who must be able to change it): the least of one file's
/// limit, the task's room and the hub's.
pub fn attachment_room(db: &Connection, user: &str, task_id: &str) -> Result<u64> {
    attachment_room_in(db, user, task_id, ATTACHMENTS_TOTAL)
}

/// As `attachment_room`, with the hub's pool `hub_total` (a cloud hub counts each account's storage instead).
pub fn attachment_room_in(db: &Connection, user: &str, task_id: &str, hub_total: u64) -> Result<u64> {
    let task = get_task(db, &device_actor(user), task_id)?;
    if !list_role(db, user, &task.list_id)?.is_some_and(Role::writes) {
        return Err(Error::Forbidden("you only view this task's space".into()));
    }
    let sum = |sql: &str, key: &str| -> Result<u64> {
        Ok(db.query_row(sql, [key], |row| row.get::<_, i64>(0))?.max(0) as u64)
    };
    let on_task = sum(
        "SELECT COALESCE(SUM(size), 0) FROM attachments WHERE task_id = ?",
        task_id,
    )?;
    let on_hub = db
        .query_row("SELECT COALESCE(SUM(size), 0) FROM attachments", [], |row| {
            row.get::<_, i64>(0)
        })?
        .max(0) as u64;
    Ok(ATTACHMENT_MAX
        .min(TASK_ATTACHMENTS_MAX.saturating_sub(on_task))
        .min(hub_total.saturating_sub(on_hub)))
}

/// A file put on a task (its bytes already kept under `id`): the task as it is now.
pub fn add_attachment(
    db: &Connection,
    user: &str,
    task_id: &str,
    id: &str,
    name: &str,
    size: u64,
    mime: &str,
) -> Result<Changed> {
    let actor = device_actor(user);
    let before = task_to_change(db, &actor, task_id)?;
    let now = now_ms();
    db.execute(
        "INSERT INTO attachments (id, task_id, name, size, mime, created_ms, created_by) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![id, task_id, name, size as i64, mime, now, user],
    )?;
    let mut task = before.clone();
    task.attachments
        .push(json!({"id": id, "name": name, "size": size, "mime": mime, "created_ms": now, "by": user}));
    finish(db, &actor, &before, task)
}

/// An attachment `user` may read: its task's id, name and type.
pub fn attachment_of(db: &Connection, user: &str, id: &str) -> Result<(String, String, String)> {
    let found: Option<(String, String, String)> = db
        .query_row(
            "SELECT task_id, name, mime FROM attachments WHERE id = ?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let (task_id, name, mime) = found.ok_or(Error::NotFound("attachment"))?;
    get_task(db, &device_actor(user), &task_id).map_err(|_| Error::NotFound("attachment"))?;
    Ok((task_id, name, mime))
}

/// Takes an attachment off its task (by someone who may change the task): the task as it is now.
pub fn remove_attachment(db: &Connection, user: &str, id: &str) -> Result<Changed> {
    let (task_id, _, _) = attachment_of(db, user, id)?;
    let actor = device_actor(user);
    let before = task_to_change(db, &actor, &task_id)?;
    db.execute("DELETE FROM attachments WHERE id = ?", [id])?;
    let mut task = before.clone();
    task.attachments.retain(|attachment| attachment["id"] != id);
    finish(db, &actor, &before, task)
}

/// A device acts for its person, reading and writing.
pub(crate) fn device_actor(user: &str) -> Actor {
    Actor {
        user_id: user.into(),
        write: true,
        principal: String::new(),
    }
}

// Comments on a task: anyone who may change it writes them; everyone who sees it reads them

pub const COMMENT_MAX: usize = 10_000;

fn comment_wire(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(db
        .query_row(
            "SELECT c.id, c.task_id, c.text, c.created_by, COALESCE(u.name, CASE c.created_by WHEN 'deleted' THEN 'Deleted account' ELSE '' END), c.created_ms, c.updated_ms \
             FROM comments c LEFT JOIN users u ON u.id = c.created_by WHERE c.id = ? AND c.deleted = 0",
            [id],
            |row| {
                Ok(
                    json!({"id": row.get::<_, String>(0)?, "task_id": row.get::<_, String>(1)?,
                          "text": row.get::<_, String>(2)?, "by": row.get::<_, String>(3)?,
                          "by_name": row.get::<_, String>(4)?, "created_ms": row.get::<_, i64>(5)?,
                          "updated_ms": row.get::<_, i64>(6)?}),
                )
            },
        )
        .optional()?)
}

/// A comment made or edited on a device of `user` (the device makes its id): the comment as kept and its task's
/// space, or `None` if it is not theirs to write (a task they only view, someone else's comment, an older edit).
pub fn comment_put(db: &Connection, user: &str, put: &Object) -> Result<Option<(Value, String)>> {
    let id = py::cut(&py::text_of(put, "id", ""), 64);
    let text = py::clean(&py::text_of(put, "text", ""), COMMENT_MAX);
    if id.is_empty() || text.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    let updated = py::int_or(put, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
    let kept: Option<(String, String, i64, i64)> = db
        .query_row(
            "SELECT task_id, created_by, updated_ms, deleted FROM comments WHERE id = ?",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let task_id = match &kept {
        Some((task_id, _, _, _)) => task_id.clone(),
        None => py::text_of(put, "task_id", ""),
    };
    let Ok(task) = task_to_change(db, &device_actor(user), &task_id) else {
        return Ok(None);
    };
    match kept {
        Some((_, by, at, deleted)) => {
            if by != user || deleted != 0 || at >= updated {
                return Ok(None);
            }
            db.execute(
                "UPDATE comments SET text = ?, updated_ms = ? WHERE id = ?",
                params![text, updated, id],
            )?;
        }
        None => {
            let created = py::int_or(put, "created_ms", updated).min(updated);
            db.execute(
                "INSERT INTO comments (id, task_id, created_by, text, created_ms, updated_ms) VALUES (?, ?, ?, ?, ?, ?)",
                params![id, task_id, user, text, created, updated],
            )?;
        }
    }
    Ok(comment_wire(db, &id)?.map(|comment| (comment, task.space_id)))
}

/// Deletes a comment of `user`'s own: its task and the task's space.
pub fn comment_delete(db: &Connection, user: &str, id: &str) -> Result<Option<(String, String)>> {
    let kept: Option<String> = db
        .query_row(
            "SELECT task_id FROM comments WHERE id = ? AND created_by = ? AND deleted = 0",
            [id, user],
            |row| row.get(0),
        )
        .optional()?;
    let Some(task_id) = kept else { return Ok(None) };
    let Ok(task) = task_to_change(db, &device_actor(user), &task_id) else {
        return Ok(None);
    };
    db.execute(
        "UPDATE comments SET deleted = 1, updated_ms = ? WHERE id = ?",
        params![now_ms(), id],
    )?;
    Ok(Some((task_id, task.space_id)))
}

/// The comments on a task `user` sees, the oldest first (`None`: no such task for them).
pub fn comments_of(db: &Connection, user: &str, task_id: &str) -> Result<Option<Vec<Value>>> {
    if get_task(db, &device_actor(user), task_id).is_err() {
        return Ok(None);
    }
    let mut query =
        db.prepare("SELECT id FROM comments WHERE task_id = ? AND deleted = 0 ORDER BY created_ms, rowid LIMIT 1000")?;
    let ids: Vec<String> = query
        .query_map([task_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut items = Vec::new();
    for id in ids {
        items.extend(comment_wire(db, &id)?);
    }
    Ok(Some(items))
}

// API tokens

/// A token an API client or MCP client uses; it is shown this once and kept only as its SHA-256.
pub fn add_token(
    db: &Connection,
    user: &str,
    name: &str,
    write: bool,
    expires_ms: Option<i64>,
) -> Result<(Value, String)> {
    let name = py::clean(name, 60);
    let name = if name.is_empty() { "API".to_string() } else { name };
    let id = crate::random::id();
    let token = format!("odt_{}", crate::random::token_urlsafe(32));
    let scopes = if write {
        format!("{READ} {WRITE}")
    } else {
        READ.to_string()
    };
    let now = now_ms();
    db.execute(
        "INSERT INTO api_tokens (id, user_id, name, token_hash, scopes, created_ms, expires_ms) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![id, user, name, crate::store::digest(&token), scopes, now, expires_ms],
    )?;
    let shown = json!({"id": id, "user_id": user, "name": name, "scopes": scopes.split(' ').collect::<Vec<_>>(),
                       "created_at": utc(now), "expires_at": expires_ms.map(utc)});
    Ok((shown, token))
}

/// A token's id, person, scopes, expiry, revocation and last use.
type TokenRow = (String, String, String, Option<i64>, Option<i64>, Option<i64>);

/// The token's person, its id and whether it writes; `None` if unknown, revoked or expired.
pub fn token_user(db: &Connection, token: &str) -> Result<Option<(String, String, bool)>> {
    let found: Option<TokenRow> = db
        .query_row(
            "SELECT id, user_id, scopes, expires_ms, revoked_ms, last_used_ms FROM api_tokens WHERE token_hash = ?",
            [crate::store::digest(token)],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let now = now_ms();
    let Some((id, user, scopes, expires, revoked, last_used)) = found else {
        return Ok(None);
    };
    if revoked.is_some() || expires.is_some_and(|expires| expires <= now) {
        return Ok(None);
    }
    // Written at most once a minute, not on every request.
    if last_used.is_none_or(|last| last < now - 60_000) {
        db.execute("UPDATE api_tokens SET last_used_ms = ? WHERE id = ?", params![now, id])?;
    }
    let write = scopes.split(' ').any(|scope| scope == WRITE);
    Ok(Some((id, user, write)))
}

pub fn tokens(db: &Connection, user: Option<&str>) -> Result<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT t.id, t.user_id, t.name, t.scopes, t.created_ms, t.last_used_ms, t.expires_ms, t.revoked_ms, d.name \
         FROM api_tokens t LEFT JOIN devices d ON d.id = t.device_id \
         WHERE ?1 IS NULL OR t.user_id = ?1 ORDER BY t.created_ms",
    )?;
    let rows = query.query_map([user], |row| {
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "user_id": row.get::<_, String>(1)?,
            "name": row.get::<_, String>(2)?,
            "scopes": row.get::<_, String>(3)?.split(' ').map(str::to_string).collect::<Vec<_>>(),
            "created_at": utc(row.get(4)?),
            "last_used_at": row.get::<_, Option<i64>>(5)?.map(utc),
            "expires_at": row.get::<_, Option<i64>>(6)?.map(utc),
            "revoked_at": row.get::<_, Option<i64>>(7)?.map(utc),
            "device": row.get::<_, Option<String>>(8)?,
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// How many tokens of `user` work now.
pub fn live_tokens(db: &Connection, user: &str) -> Result<i64> {
    Ok(db.query_row(
        "SELECT COUNT(*) FROM api_tokens WHERE user_id = ? AND revoked_ms IS NULL \
         AND (expires_ms IS NULL OR expires_ms > ?)",
        params![user, now_ms()],
        |row| row.get(0),
    )?)
}

/// Revokes a token of `user` (any person's when `None`); whether there was one.
pub fn revoke_token(db: &Connection, user: Option<&str>, id: &str) -> Result<bool> {
    Ok(db.execute(
        "UPDATE api_tokens SET revoked_ms = ? WHERE id = ? AND revoked_ms IS NULL AND (?3 IS NULL OR user_id = ?3)",
        params![now_ms(), id, user],
    )? > 0)
}

/// An object made of the pairs given (for the JSON answers).
pub fn object(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect::<Map<_, _>>(),
    )
}

/// Due moments kept before due dates (devices of protocol 2 sent only `due_ms`): given their date and time here,
/// once, as the hub starts. How many.
pub fn backfill_due(db: &Connection, clock: &Clock) -> Result<usize> {
    let mut query = db.prepare("SELECT id, due_ms FROM tasks WHERE due_ms > 0 AND due_date IS NULL")?;
    let found: Vec<(String, i64)> = query
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, due) in &found {
        if let Some((date, time)) = clock.split(*due) {
            db.execute(
                "UPDATE tasks SET due_date = ?, due_time = ? WHERE id = ?",
                params![date, time, id],
            )?;
        }
    }
    Ok(found.len())
}

/// The bytes of the attachments a person put (on a cloud hub: their account's storage, with their sent files).
pub fn attachment_bytes(db: &Connection, person: &str) -> Result<u64> {
    Ok(db
        .query_row(
            "SELECT COALESCE(SUM(size), 0) FROM attachments WHERE created_by = ?",
            [person],
            |row| row.get::<_, i64>(0),
        )?
        .max(0) as u64)
}

// A cloud account deleted, and its data exported

/// Who wrote what a deleted account left in spaces others keep (comments, tasks, attachments): shown as
/// "Deleted account".
pub const DELETED_PERSON: &str = "deleted";

/// What deleting an account changed, for the hub to tell and to clean up after the commit.
#[derive(Debug, Default)]
pub struct DeletedAccount {
    /// Its devices (their sockets close).
    pub devices: Vec<String>,
    /// Spaces others keep: the space, whoever became its owner, and its tasks that changed.
    pub shared: Vec<(String, Option<String>, Vec<Task>)>,
    /// Spaces gone with it (no one else was in them).
    pub spaces: Vec<String>,
    /// The files of attachments gone with those spaces.
    pub attachments: Vec<String>,
}

/// Deletes a person and everything that is theirs alone, in one transaction: spaces no one else is in (lists,
/// tasks, comments, attachments); a shared space they were the last owner of gets the member longest in it as its
/// owner; what they wrote in shared spaces stays, by `DELETED_PERSON`. No row keeps their id. `None` if there is
/// no such person.
pub fn delete_account(db: &Connection, person: &str) -> Result<Option<DeletedAccount>> {
    let tx = db.unchecked_transaction()?;
    let known: i64 = tx.query_row("SELECT COUNT(*) FROM users WHERE id = ?", [person], |row| row.get(0))?;
    if known == 0 {
        return Ok(None);
    }
    // Invitations waiting for this address go with it.
    tx.execute(
        "DELETE FROM email_space_invites WHERE email = (SELECT lower(email) FROM users WHERE id = ?)",
        [person],
    )?;
    let mut gone = DeletedAccount::default();
    let spaces: Vec<(String, String)> = {
        let mut query = tx.prepare("SELECT space_id, role FROM space_members WHERE user_id = ? ORDER BY rowid")?;
        query
            .query_map([person], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (space, role) in spaces {
        let others: Vec<(String, String)> = {
            let mut query = tx.prepare(
                "SELECT user_id, role FROM space_members WHERE space_id = ? AND user_id <> ? ORDER BY rowid",
            )?;
            query
                .query_map(params![space, person], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        if others.is_empty() {
            let mut query =
                tx.prepare("SELECT id FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE space_id = ?)")?;
            let files = query
                .query_map([&space], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            gone.attachments.extend(files);
            let in_space = "IN (SELECT id FROM tasks WHERE space_id = ?)";
            for sql in [
                format!("DELETE FROM attachments WHERE task_id {in_space}"),
                format!("DELETE FROM comments WHERE task_id {in_space}"),
                format!("DELETE FROM member_task_plan WHERE task_id {in_space}"),
                "DELETE FROM tasks WHERE space_id = ?".to_string(),
                "DELETE FROM lists WHERE space_id = ?".to_string(),
                "DELETE FROM space_invites WHERE space_id = ?".to_string(),
                "DELETE FROM email_space_invites WHERE space_id = ?".to_string(),
                "DELETE FROM person_invites WHERE space_id = ?".to_string(),
                "DELETE FROM space_members WHERE space_id = ?".to_string(),
                "DELETE FROM spaces WHERE id = ?".to_string(),
            ] {
                tx.execute(&sql, [&space])?;
            }
            gone.spaces.push(space);
            continue;
        }
        let mut owner = None;
        if role == "owner" && !others.iter().any(|(_, role)| role == "owner") {
            let heir = others[0].0.clone();
            tx.execute(
                "UPDATE space_members SET role = 'owner' WHERE space_id = ? AND user_id = ?",
                params![space, heir],
            )?;
            owner = Some(heir);
        }
        tx.execute(
            "DELETE FROM space_members WHERE space_id = ? AND user_id = ?",
            params![space, person],
        )?;
        gone.shared.push((space, owner, Vec::new()));
    }
    // What they left in the spaces others keep, deleted tasks too: by no one known, and assigned to them no more.
    let marked = format!("%{person}%");
    let touched: Vec<Task> = {
        let mut query = tx.prepare(
            "SELECT * FROM tasks WHERE created_by = ?1 OR remind_by = ?1 OR assignees LIKE ?2 OR attachments LIKE ?2",
        )?;
        query
            .query_map(params![person, marked], task_of)?
            .collect::<rusqlite::Result<_>>()?
    };
    let now = now_ms();
    for mut task in touched {
        task.assignees.retain(|assigned| assigned != person);
        for attachment in &mut task.attachments {
            if attachment.get("by").and_then(Value::as_str) == Some(person) {
                attachment["by"] = json!(DELETED_PERSON);
            }
        }
        if task.created_by == person {
            task.created_by = DELETED_PERSON.to_string();
        }
        if task.remind_by.as_deref() == Some(person) {
            task.remind_by = None;
        }
        task.version += 1;
        task.updated_ms = now.max(task.updated_ms + 1);
        tx.execute(
            "UPDATE tasks SET created_by = ?, remind_by = ?, assignees = ?, attachments = ?, version = ?, \
             updated_ms = ? WHERE id = ?",
            params![
                task.created_by,
                task.remind_by,
                json_text(task.assignees.clone()),
                json_text(task.attachments.clone()),
                task.version,
                task.updated_ms,
                task.id
            ],
        )?;
        let live: i64 = tx.query_row("SELECT deleted FROM tasks WHERE id = ?", [&task.id], |row| row.get(0))?;
        if live == 0
            && let Some(shared) = gone.shared.iter_mut().find(|(space, _, _)| *space == task.space_id)
        {
            shared.2.push(task);
        }
    }
    for table in ["comments", "attachments"] {
        tx.execute(
            &format!("UPDATE {table} SET created_by = ? WHERE created_by = ?"),
            params![DELETED_PERSON, person],
        )?;
    }
    gone.devices = {
        let mut query = tx.prepare("SELECT id FROM devices WHERE user_id = ?")?;
        query
            .query_map([person], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    tx.execute(
        "DELETE FROM idempotency WHERE principal IN (SELECT 'device:' || id FROM devices WHERE user_id = ?1) \
         OR principal IN (SELECT 'token:' || id FROM api_tokens WHERE user_id = ?1) OR principal LIKE ?2",
        params![person, marked],
    )?;
    for sql in [
        "DELETE FROM devices WHERE user_id = ?1",
        "DELETE FROM api_tokens WHERE user_id = ?1",
        "DELETE FROM oauth_tokens WHERE user_id = ?1",
        "DELETE FROM signin_codes WHERE user_id = ?1",
        "DELETE FROM space_invites WHERE person_id = ?1 OR invited_by = ?1",
        "DELETE FROM email_space_invites WHERE invited_by = ?1",
        "DELETE FROM person_invites WHERE invited_by = ?1",
        "DELETE FROM external_identity_bindings WHERE person_id = ?1",
        "DELETE FROM person_state WHERE person_id = ?1",
        "DELETE FROM member_task_plan WHERE person_id = ?1",
        "DELETE FROM users WHERE id = ?1",
    ] {
        tx.execute(sql, [person])?;
    }
    tx.commit()?;
    Ok(Some(gone))
}

/// Everything `actor` can read, for them to keep: `{me, spaces, lists, tasks, comments, plan, attachments}`
/// (attachments as `{id, task_id, name, size, url}`, fetched with the same token).
pub fn export(db: &Connection, actor: &Actor, clock: &Clock) -> Result<Value> {
    let tasks = tasks_of(db, &actor.user_id)?;
    let mut comments = Vec::new();
    let mut attachments = Vec::new();
    for task in &tasks {
        comments.extend(comments_of(db, &actor.user_id, &task.id)?.unwrap_or_default());
        for attachment in &task.attachments {
            let id = attachment.get("id").and_then(Value::as_str).unwrap_or_default();
            attachments.push(json!({
                "id": id,
                "task_id": task.id,
                "name": attachment.get("name"),
                "size": attachment.get("size"),
                "url": format!("/v1/attachments/{id}"),
            }));
        }
    }
    let plan: Vec<Value> = personal_plan(db, actor)?
        .into_iter()
        .map(|(task_id, day)| json!({"task_id": task_id, "day": day}))
        .collect();
    Ok(json!({
        "me": me_wire(db, &actor.user_id)?,
        "exported_ms": now_ms(),
        "spaces": team_of(db, &actor.user_id)?,
        "lists": list_lists(db, actor)?,
        "tasks": tasks.iter().map(|task| task.api(clock)).collect::<Vec<_>>(),
        "comments": comments,
        "plan": plan,
        "attachments": attachments,
    }))
}

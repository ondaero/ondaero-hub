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

use crate::agents::{lists_view, spaces_view};
use crate::db::{Cell, Db, OptionalExtension, Row};
use crate::params;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use ring::digest::{SHA256, digest as sha256};
use serde_json::{Map, Value, json};

use crate::py::{self, Object};
use crate::store::{CLOCK_AHEAD_MS, TOMBSTONE_MS, now_ms};

pub const TITLE_MAX: usize = 500;
pub const NOTE_MAX: usize = 60_000;
const RANK_MAX: usize = 200;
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

/// A time zone to read wall-clock times and "today" in: a person's own (`clock_of`), else the hub's.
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

    /// The zone `name`, or this one if it is none.
    pub fn in_zone(&self, name: Option<&str>) -> Clock {
        name.and_then(|name| TimeZone::get(name).ok().map(|zone| (zone, name)))
            .map_or_else(
                || self.clone(),
                |(zone, name)| Clock {
                    zone,
                    name: name.to_string(),
                },
            )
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

    /// A moment given as text: RFC 3339 with an offset or `Z`; with a zone of its own
    /// (`2027-03-28T09:00[Europe/Kyiv]`); or a wall-clock `YYYY-MM-DDTHH:MM[:SS]` or `tomorrow 09:00` taken as here. A
    /// time the clocks skip in spring is as much later; one they go through twice in autumn is the first.
    pub fn parse_moment(&self, text: &str) -> Option<i64> {
        let text = text.trim();
        if let Ok(at) = text.parse::<Timestamp>() {
            return Some(at.as_millisecond());
        }
        if let Some((local, zone)) = text.strip_suffix(']').and_then(|text| text.split_once('[')) {
            let zone = TimeZone::get(zone).ok()?;
            let local: jiff::civil::DateTime = local.parse().ok()?;
            return Some(local.to_zoned_datetime(zone).ok()?.timestamp().as_millisecond());
        }
        if let Some((day, time)) = text.split_once([' ', 'T'])
            && matches!(day, "today" | "tomorrow")
        {
            return self.moment(&self.parse_date(day)?, Some(time));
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
    /// The person: what is made or changed is theirs.
    pub user_id: String,
    /// As whom it sees and may change: the person themselves, or an integration (`agents::VIA`), which sees only what
    /// it was given. Every question of access is asked of these, never of `user_id`.
    pub eyes: String,
    /// An integration given only some of what the person has (`agents::not_limited`).
    pub limited: bool,
    /// The token lets it change things (`tasks:write`), not only read.
    pub write: bool,
    /// What it changes waits for the person's approval in their own app (`api::approval`).
    pub approval: bool,
    /// Its own id (`device:…`, `token:…`, `oauth:…`): an idempotency key is one caller's.
    pub principal: String,
}

impl Actor {
    /// The person themselves, through their own app.
    pub fn person(user_id: &str, write: bool, principal: impl Into<String>) -> Actor {
        Actor {
            user_id: user_id.into(),
            eyes: user_id.into(),
            limited: false,
            write,
            approval: false,
            principal: principal.into(),
        }
    }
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
    /// A connected calendar's provider did not do it.
    Calendar(crate::calendar::Trouble),
    Db(crate::db::Error),
}

impl From<crate::db::Error> for Error {
    fn from(error: crate::db::Error) -> Error {
        Error::Db(error)
    }
}

impl From<crate::calendar::Trouble> for Error {
    fn from(trouble: crate::calendar::Trouble) -> Error {
        Error::Calendar(trouble)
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
async fn list_role(db: &mut Db, user: &str, list: &str) -> Result<Option<Role>> {
    Ok(db
        .query_row(
            &format!("SELECT role FROM {} WHERE user_id=? AND list_id=?", lists_view(user)),
            [user, list],
            |r| r.get::<_, String>(0),
        )
        .await
        .optional()?
        .map(|s| Role::of(&s)))
}

pub async fn list_layouts(db: &mut Db, actor: &Actor) -> Result<std::collections::BTreeMap<String, String>> {
    let statement = format!(
        "SELECT p.list_id,p.layout FROM member_list_layout p
         JOIN {} a ON a.list_id=p.list_id WHERE a.user_id=? AND p.person_id=?",
        lists_view(&actor.eyes)
    );
    Ok(db
        .query_map(&statement, [&actor.eyes, &actor.user_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .await?
        .into_iter()
        .collect())
}

pub async fn set_layout(db: &mut Db, actor: &Actor, list: &str, layout: &str) -> Result<Value> {
    if !actor.write {
        return Err(Error::Scope);
    }
    list_role(db, &actor.eyes, list).await?.ok_or(Error::NotFound("list"))?;
    if !matches!(layout, "list" | "board") {
        return Err(invalid("layout", "expected list or board"));
    }
    db.execute(
        "INSERT INTO member_list_layout(person_id,list_id,layout) VALUES (?,?,?)
         ON CONFLICT(person_id,list_id) DO UPDATE SET layout=excluded.layout",
        params![actor.user_id, list, layout],
    )
    .await?;
    Ok(json!({"t":"team_layout_changed","list_id":list,"layout":layout}))
}

/// The view of `member_view_sort` that is not a list.
pub const MY_DAY: &str = "my_day";

/// A place in an order made by hand: texts compared byte by byte. One ending in `0` has no place just before it.
pub fn valid_rank(text: &str) -> bool {
    (1..=RANK_MAX).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric()) && !text.ends_with('0')
}

fn rank_field(text: &str) -> Result<String> {
    if valid_rank(text) {
        Ok(text.into())
    } else {
        Err(invalid("rank", "1 to 200 of 0-9, A-Z and a-z, not ending in 0"))
    }
}

/// Puts a task somewhere else: among its list's tasks, in another column or another list. Only these fields change, so
/// it needs no version: whoever edits the task meanwhile loses nothing, and the last of two moves counts.
pub async fn move_task(db: &mut Db, actor: &Actor, id: &str, to: &Place) -> Result<Changed> {
    let mut tx = db.begin().await?;
    let db = &mut *tx;
    let before = task_to_change(db, actor, id).await?;
    let mut task = before.clone();
    if let Some(list_id) = to.list_id.as_deref().filter(|list| *list != task.list_id) {
        let list = list_to_fill(db, list_id).await?.ok_or(Error::NotFound("list"))?;
        write_board(db, actor, &list.id).await?;
        task.list_id = list.id;
        task.space_id = list.space_id;
        task.column_id = None;
        step_owners(db, &mut task, &before.subtasks, false).await?;
    }
    match &to.column_id {
        Change::Keep => {}
        Change::Clear => task.column_id = None,
        Change::Set(column) => task.column_id = Some(column_field(db, &task.list_id, column).await?),
    }
    match &to.rank {
        Change::Keep => {}
        Change::Clear => task.rank = None,
        Change::Set(rank) => task.rank = Some(rank_field(rank)?),
    }
    let changed = finish(db, actor, &before, task).await?;
    tx.commit().await?;
    Ok(changed)
}

/// Where `move_task` puts a task.
#[derive(Clone, Debug, Default)]
pub struct Place {
    pub rank: Change<String>,
    pub list_id: Option<String>,
    pub column_id: Change<String>,
}

impl Place {
    pub fn of(args: &Object) -> Result<Place> {
        Ok(Place {
            rank: Change::of(args, "rank")?,
            list_id: match Change::of(args, "list_id")? {
                Change::Keep => None,
                Change::Set(list) => Some(list),
                Change::Clear => return Err(invalid("list_id", "a task stays in a list")),
            },
            column_id: Change::of(args, "column_id")?,
        })
    }
}

/// Effective sorts for this caller and their personal My day positions.
pub async fn personal_order(db: &mut Db, actor: &Actor) -> Result<Value> {
    let space = crate::config::setting("MANUAL_ORDER_SPACE_ID", "");
    order_with_default(db, actor, space.trim()).await
}

/// A board guest sees a synthetic space, so match the real space only after checking list access.
/// Defaults are computed at read time for new members and boards. An explicit sort always wins.
pub async fn order_with_default(db: &mut Db, actor: &Actor, space: &str) -> Result<Value> {
    let view = lists_view(&actor.eyes);
    let sorts = format!(
        "SELECT p.view, p.sort FROM member_view_sort p WHERE p.person_id = ?1 AND (p.view = '{MY_DAY}' \
         OR EXISTS (SELECT 1 FROM {view} a WHERE a.user_id = ?2 AND a.list_id = p.view))"
    );
    let ranks = format!(
        "SELECT p.task_id, p.rank FROM member_task_rank p JOIN tasks t ON t.id = p.task_id AND t.deleted = 0 \
         JOIN {view} a ON a.list_id = t.list_id AND a.user_id = ?2 WHERE p.person_id = ?1"
    );
    let mut found = Vec::new();
    for query in [sorts, ranks] {
        let rows: Vec<(String, String)> = db
            .query_map(&query, [&actor.user_id, &actor.eyes], |r| Ok((r.get(0)?, r.get(1)?)))
            .await?;
        found.push(Value::Object(
            rows.into_iter().map(|(key, value)| (key, json!(value))).collect(),
        ));
    }
    let ranks = found.pop();
    let mut sorts = found.pop().unwrap_or_else(|| json!({}));
    if !space.is_empty() {
        let visible = format!(
            "SELECT a.list_id FROM {view} a JOIN lists l ON l.id = a.list_id \
             WHERE a.user_id = ?1 AND l.space_id = ?2"
        );
        let ids: Vec<String> = db
            .query_map(&visible, [actor.eyes.as_str(), space], |row| row.get(0))
            .await?;
        for id in ids {
            if sorts.get(&id).is_none() {
                sorts[id] = json!("manual");
            }
        }
    }
    Ok(json!({"sorts": sorts, "day_ranks": ranks}))
}

/// Whether the person sees a list (or My day) in the order made by hand.
pub async fn set_sort(db: &mut Db, actor: &Actor, view: &str, sort: &str) -> Result<Value> {
    if !actor.write {
        return Err(Error::Scope);
    }
    if view != MY_DAY {
        list_role(db, &actor.eyes, view).await?.ok_or(Error::NotFound("list"))?;
    }
    if !matches!(sort, "auto" | "manual") {
        return Err(invalid("sort", "expected auto or manual"));
    }
    db.execute(
        "INSERT INTO member_view_sort (person_id, view, sort) VALUES (?, ?, ?) \
         ON CONFLICT(person_id, view) DO UPDATE SET sort = excluded.sort",
        params![actor.user_id, view, sort],
    )
    .await?;
    Ok(json!({"t": "team_order_changed", "view": view, "sort": sort}))
}

/// Where the person has a task in their own My day: its list, the task and everyone else's day stay as they are, so a
/// viewer may too.
pub async fn set_day_rank(db: &mut Db, actor: &Actor, task_id: &str, rank: Option<&str>) -> Result<Value> {
    if !actor.write {
        return Err(Error::Scope);
    }
    get_task(db, actor, task_id).await?;
    match rank {
        Some(rank) => {
            db.execute(
                "INSERT INTO member_task_rank (person_id, task_id, rank) VALUES (?, ?, ?) \
                 ON CONFLICT(person_id, task_id) DO UPDATE SET rank = excluded.rank",
                params![actor.user_id, task_id, rank_field(rank)?],
            )
            .await?
        }
        None => {
            db.execute(
                "DELETE FROM member_task_rank WHERE person_id = ? AND task_id = ?",
                [&actor.user_id, task_id],
            )
            .await?
        }
    };
    Ok(json!({"t": "team_order_changed", "task_id": task_id, "rank": rank}))
}

pub(crate) async fn write_board(db: &mut Db, actor: &Actor, list: &str) -> Result<()> {
    let r = list_role(db, &actor.eyes, list).await?.ok_or(Error::NotFound("list"))?;
    if !actor.write {
        return Err(Error::Scope);
    }
    if !r.writes() {
        return Err(Error::Forbidden("read-only board".into()));
    }
    Ok(())
}

pub async fn guests(db: &mut Db, list: &str) -> Result<Vec<String>> {
    let q = "SELECT user_id FROM board_access WHERE list_id=? AND accepted=1";
    Ok(db.query_map(q, [list], |r| r.get(0)).await?)
}

pub async fn board_invite(
    db: &mut Db,
    actor: &Actor,
    list: &str,
    person: Option<&str>,
    email: Option<&str>,
    access: &str,
) -> Result<Option<String>> {
    let board = list_row(db, list).await?.ok_or(Error::NotFound("list"))?;
    owns(db, actor, &board.space_id).await?;
    if board.is_default || is_personal(db, &board.space_id, &actor.user_id).await? {
        return Err(invalid("list_id", "choose a shared board"));
    }
    if !matches!(access, "viewer" | "editor") {
        return Err(invalid("role", "editor or viewer"));
    }
    let user = match (person, email) {
        (Some(id), None) if shares_a_space(db, &actor.user_id, id).await? => id.to_owned(),
        (None, Some(mail)) => {
            let addr = invite_mail_address(mail).ok_or_else(|| invalid("email", "invalid email"))?;
            let Some(id) = person_by_email(db, &addr).await? else {
                return Ok(None);
            };
            id
        }
        _ => return Err(Error::NotFound("person")),
    };
    if list_role(db, &user, list).await?.is_some() {
        return Ok(None);
    }
    let id = format!("board:{}", crate::random::id());
    db.execute(
        "INSERT INTO board_access(id,list_id,user_id,invited_by,role,expires_ms) VALUES(?,?,?,?,?,?)
        ON CONFLICT(list_id,user_id) DO UPDATE SET id=excluded.id,invited_by=excluded.invited_by,
        role=excluded.role,expires_ms=excluded.expires_ms WHERE board_access.accepted=0",
        params![id, list, user, actor.user_id, access, now_ms() + SPACE_INVITE_MS],
    )
    .await?;
    Ok(Some(user))
}

async fn board_invites(db: &mut Db, user: &str) -> Result<Vec<Value>> {
    let q = "SELECT a.id,a.list_id,l.name,a.role,a.expires_ms FROM board_access a
        JOIN lists l ON l.id=a.list_id JOIN space_members m ON m.space_id=l.space_id AND m.user_id=a.invited_by
        WHERE m.role='owner' AND l.deleted=0 AND a.user_id=? AND a.accepted=0 AND a.expires_ms>?";
    Ok(db
        .query_map(q, params![user, now_ms()], |r| {
            Ok(json!({
                "id":r.get::<_,String>(0)?,"list_id":r.get::<_,String>(1)?,"space_name":r.get::<_,String>(2)?,
                "role":r.get::<_,String>(3)?,"expires_ms":r.get::<_,i64>(4)?
            }))
        })
        .await?)
}

async fn accept_board(db: &mut Db, actor: &Actor, id: &str) -> Result<(String, bool)> {
    let mut tx = db.begin().await?;
    let list = board_invites(&mut tx, &actor.user_id)
        .await?
        .into_iter()
        .find(|v| v["id"] == id)
        .and_then(|v| v["list_id"].as_str().map(str::to_owned))
        .ok_or(Error::NotFound("invite"))?;
    if list_role(&mut tx, &actor.user_id, &list).await?.is_some() {
        return Err(Error::NotFound("invite"));
    }
    let taken = tx
        .execute(
            "UPDATE board_access SET accepted=1 WHERE id=? AND user_id=? AND accepted=0",
            params![id, actor.user_id],
        )
        .await?;
    if taken == 0 {
        return Err(Error::NotFound("invite"));
    }
    tx.commit().await?;
    Ok((format!("board:{list}"), true))
}

pub async fn board_for_event(db: &mut Db, event: &Value) -> Result<Option<String>> {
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
                .await
                .optional()?)
        }
        _ => Ok(None),
    }
}

async fn role(db: &mut Db, user: &str, space: &str) -> Result<Option<Role>> {
    Ok(db
        .query_row(
            &format!(
                "SELECT role FROM {} WHERE user_id = ? AND space_id = ?",
                spaces_view(user)
            ),
            [user, space],
            |row| row.get::<_, String>(0),
        )
        .await
        .optional()?
        .map(|text| Role::of(&text)))
}

/// The caller may read what is in `space` (else: not found).
async fn readable(db: &mut Db, actor: &Actor, space: &str, what: &'static str) -> Result<Role> {
    role(db, &actor.eyes, space).await?.ok_or(Error::NotFound(what))
}

/// The caller may change what is in `space`.
async fn writable(db: &mut Db, actor: &Actor, space: &str, what: &'static str) -> Result<()> {
    let role = readable(db, actor, space, what).await?;
    if !actor.write {
        return Err(Error::Scope);
    }
    if !role.writes() {
        return Err(Error::Forbidden(format!("you only view this {what}'s space")));
    }
    Ok(())
}

/// The spaces a person is in, with their role there.
pub async fn spaces(db: &mut Db, user: &str) -> Result<Vec<(String, String, Role)>> {
    let query = format!(
        "SELECT s.id, s.name, m.role FROM spaces s JOIN {} m ON m.space_id = s.id \
         WHERE m.user_id = ? ORDER BY s.created_ms, s.rowid",
        spaces_view(user)
    );
    let rows = db
        .query_map(&query, [user], |row| {
            Ok((row.get(0)?, row.get(1)?, Role::of(&row.get::<_, String>(2)?)))
        })
        .await?;
    let mut result: Vec<_> = rows;
    let guest = format!(
        "SELECT a.space_id,l.name,a.role FROM {} a JOIN lists l ON a.list_id=l.id \
         WHERE a.user_id=? AND a.space_id LIKE 'board:%'",
        lists_view(user)
    );
    result.extend(
        db.query_map(&guest, [user], |r| {
            Ok((r.get(0)?, r.get(1)?, Role::of(&r.get::<_, String>(2)?)))
        })
        .await?,
    );
    Ok(result)
}

/// The users of a space: whom its tasks are told to.
pub async fn members(db: &mut Db, space: &str) -> Result<Vec<String>> {
    if let Some(list) = space.strip_prefix("board:") {
        let q = "SELECT user_id FROM list_access WHERE list_id=?";
        return Ok(db.query_map(q, [list], |r| r.get(0)).await?);
    }
    let query = "SELECT user_id FROM space_members WHERE space_id = ?";
    Ok(db.query_map(query, [space], |row| row.get(0)).await?)
}

// People

pub async fn user_name(db: &mut Db, user: &str) -> Result<Option<String>> {
    Ok(db
        .query_row("SELECT name FROM users WHERE id = ?", [user], |row| row.get(0))
        .await
        .optional()?)
}

/// A new person with a space of their own (they own it) and a first list there.
pub async fn add_user(db: &mut Db, name: &str) -> Result<(String, String, String)> {
    let name = py::clean(name, 60);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    let now = now_ms();
    let (user, space, list) = (crate::random::id(), crate::random::id(), crate::random::id());
    let mut tx = db.begin().await?;
    tx.execute(
        "INSERT INTO users (id, name, created_ms) VALUES (?, ?, ?)",
        params![user, name, now],
    )
    .await?;
    tx.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, 'Personal', ?)",
        params![space, now],
    )
    .await?;
    tx.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'owner')",
        params![space, user],
    )
    .await?;
    tx.execute(
        "INSERT INTO lists (id, space_id, name, position, is_default, created_ms, updated_ms) \
         VALUES (?, ?, 'Tasks', 0, 1, ?, ?)",
        params![list, space, now, now],
    )
    .await?;
    tx.commit().await?;
    Ok((user, space, list))
}

pub async fn users(db: &mut Db) -> Result<Vec<Value>> {
    let query = "SELECT id, name, created_ms, email FROM users ORDER BY created_ms, rowid";
    let rows = db
        .query_map(query, (), |row| {
            Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?,
                  "created_ms": row.get::<_, i64>(2)?, "email": row.get::<_, Option<String>>(3)?}))
        })
        .await?;
    Ok(rows)
}

// Teams: who is in which space

/// A person of a space as devices get them: `{space_id, person_id, name, role}`.
pub async fn member_wire(db: &mut Db, space: &str, person: &str) -> Result<Option<Value>> {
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
        ).await
        .optional()?)
}

/// Who the person is, their spaces (with their role there) and the people of those spaces: the welcome's `me`,
/// `spaces` and `members`.
pub async fn team_of(db: &mut Db, actor: &Actor) -> Result<Value> {
    let user = actor.user_id.as_str();
    let spaces = spaces(db, &actor.eyes).await?;
    let wire = |row: &Row| {
        Ok((
            row.get::<_, String>(0)?,
            json!({"space_id": row.get::<_, String>(0)?, "person_id": row.get::<_, String>(1)?,
                   "name": row.get::<_, String>(2)?, "role": row.get::<_, String>(3)?}),
        ))
    };
    // The people of the spaces they are in, and of the boards they are a guest of.
    let query = "SELECT m.space_id, u.id, u.name, m.role, m.rowid AS at FROM space_members m \
             JOIN space_members mine ON mine.space_id = m.space_id AND mine.user_id = ?1 \
             JOIN users u ON u.id = m.user_id \
         UNION ALL SELECT 'board:' || a.list_id, u.id, u.name, a.role, 0 FROM list_access a \
             JOIN board_access mine ON mine.list_id = a.list_id AND mine.user_id = ?1 AND mine.accepted = 1 \
             JOIN users u ON u.id = a.user_id \
         ORDER BY 5, 2";
    let found: Vec<(String, Value)> = db.query_map(query, [user], wire).await?;
    let mut members = Vec::with_capacity(found.len());
    for (space, _, _) in &spaces {
        members.extend(
            found
                .iter()
                .filter(|(at, _)| at == space)
                .map(|(_, member)| member.clone()),
        );
    }
    // The guests of the boards in the spaces they are in.
    let query = "SELECT 'board:' || a.list_id, u.id, u.name, a.role FROM board_access a \
         JOIN lists l ON l.id = a.list_id JOIN space_members m ON m.space_id = l.space_id AND m.user_id = ?1 \
         JOIN users u ON u.id = a.user_id WHERE a.accepted = 1 AND l.deleted = 0 ORDER BY a.list_id, u.id";
    let guests: Vec<(String, Value)> = db.query_map(query, [user], wire).await?;
    // An integration hears only of the guests of the boards it sees.
    let seen: Option<std::collections::HashSet<String>> = match crate::agents::is_integration(&actor.eyes) {
        true => Some(
            lists_of(db, &actor.eyes)
                .await?
                .into_iter()
                .map(|list| format!("board:{}", list.id))
                .collect(),
        ),
        false => None,
    };
    members.extend(
        guests
            .into_iter()
            .filter(|(board, _)| seen.as_ref().is_none_or(|seen| seen.contains(board)))
            .map(|(_, member)| member),
    );
    Ok(json!({
        "board_invites":true,
        "me": me_wire(db, user).await?,
        "spaces": spaces.iter().map(|(id, name, role)| json!({"id": id, "name": name, "role": role.name()}))
            .collect::<Vec<_>>(),
        "members": members,
    }))
}

/// A space shared by its people, made by the caller (its owner), with a first list of the same name.
pub async fn create_space(db: &mut Db, actor: &Actor, name: &str) -> Result<(String, List)> {
    create_space_once(db, actor, name, None)
        .await
        .map(|(space, list, _)| (space, list))
}

/// The existing request ledger stores the first list id under a separate key namespace.
/// Replays are subject to current membership. Never recreate a deleted workspace from a retry.
pub async fn create_space_once(
    db: &mut Db,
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
    let mut tx = db.begin().await?;
    let now = now_ms();
    let key = key.map(|k| format!("space:{k}"));
    if let Some(key) = &key {
        // The same request twice at once: the second waits, and then finds what the first made.
        tx.exclusive(&format!("request:{}:{key}", actor.principal)).await?;
        let previous: Option<(String, String)> = tx
            .query_row(
                "SELECT fingerprint,task_id FROM idempotency WHERE principal=? AND key=? AND created_ms>=?",
                params![actor.principal, key, now - KEY_KEPT_MS],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .await
            .optional()?;
        if let Some((fingerprint, id)) = previous {
            if fingerprint != crate::store::digest(&name) {
                return Err(Error::KeyReused);
            }
            let list = list_row(&mut tx, &id).await?.ok_or(Error::NotFound("space"))?;
            if actor.limited {
                write_board(&mut tx, actor, &list.id)
                    .await
                    .map_err(|error| match error {
                        Error::NotFound(_) => Error::NotFound("space"),
                        other => other,
                    })?;
            } else {
                owns(&mut tx, actor, &list.space_id).await?;
            }
            tx.commit().await?;
            return Ok((list.space_id.clone(), list, true));
        }
    }
    let space = crate::random::id();
    tx.execute(
        "INSERT INTO spaces (id, name, created_ms) VALUES (?, ?, ?)",
        params![space, name, now],
    )
    .await?;
    tx.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, 'owner')",
        params![space, actor.user_id],
    )
    .await?;
    if actor.limited
        && let Some(id) = crate::agents::id_of(actor)
    {
        // An integration works in the space it made; nobody else's is opened by this.
        crate::agents::give(&mut tx, id, &space, "", "write").await?;
    }
    let list = create_list(&mut tx, actor, &name, Some(&space)).await?;
    if let Some(key) = key {
        remember(&mut tx, actor, &key, &crate::store::digest(&name), &list.id, now).await?;
    }
    tx.commit().await?;
    Ok((space, list, false))
}

/// What a request with an idempotency key made.
async fn remember(db: &mut Db, actor: &Actor, key: &str, fingerprint: &str, id: &str, now: i64) -> Result<()> {
    db.execute(
        "INSERT INTO idempotency (principal, key, fingerprint, task_id, created_ms) VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(principal, key) DO UPDATE SET fingerprint = excluded.fingerprint, task_id = excluded.task_id, \
         created_ms = excluded.created_ms",
        params![actor.principal, key, fingerprint, id, now],
    )
    .await?;
    Ok(())
}

/// Nobody else changes who is in `space`, or deletes it, before this transaction ends.
async fn lock_space(tx: &mut Db, space: &str) -> Result<()> {
    if tx.postgres() {
        tx.query_row("SELECT 1 FROM spaces WHERE id = ? FOR UPDATE", [space], |_| Ok(()))
            .await
            .optional()?;
    }
    Ok(())
}

/// Nobody else changes this person (or counts what is theirs to add to it) before this transaction ends. Whether there
/// is such a person.
pub async fn lock_person(tx: &mut Db, person: &str) -> crate::db::Result<bool> {
    let query = format!("SELECT 1 FROM users WHERE id = ?{}", tx.for_update());
    Ok(tx.query_row(&query, [person], |_| Ok(())).await.optional()?.is_some())
}

/// A preview is bound to the owner's exact workspace and its current contents.
pub async fn space_preview(db: &mut Db, actor: &Actor, space: &str) -> Result<Value> {
    owns(db, actor, space).await?;
    if space.starts_with("board:")
        || db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM lists WHERE space_id=? AND is_default=1)",
                [space],
                |r| r.get::<_, bool>(0),
            )
            .await?
    {
        return Err(Error::DefaultList);
    }
    let name: String = db
        .query_row("SELECT name FROM spaces WHERE id=?", [space], |r| r.get(0))
        .await?;
    let q = "SELECT 'l' AS kind,id,CAST(updated_ms AS TEXT) AS stamp FROM lists WHERE space_id=?1 AND deleted=0
        UNION ALL SELECT 't',t.id,CAST(t.version AS TEXT) FROM tasks t JOIN lists l ON t.list_id=l.id WHERE l.space_id=?1 AND t.deleted=0
        UNION ALL SELECT 'm',user_id,role FROM space_members WHERE space_id=?1
        UNION ALL SELECT 'c',c.id,CAST(c.updated_ms AS TEXT) FROM comments c JOIN tasks t ON c.task_id=t.id JOIN lists l ON t.list_id=l.id WHERE l.space_id=?1 AND c.deleted=0
        UNION ALL SELECT 'a',a.id,'0' FROM attachments a JOIN tasks t ON a.task_id=t.id JOIN lists l ON t.list_id=l.id WHERE l.space_id=?1
        ORDER BY 1,2";
    let rows: Vec<(String, String, String)> = db
        .query_map(q, [space], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .await?;
    let mut hash = ring::digest::Context::new(&SHA256);
    hash.update(json!([space, name, actor.user_id]).to_string().as_bytes());
    let (mut lists, mut tasks) = (0, 0);
    for (kind, id, stamp) in rows {
        lists += i64::from(kind == "l");
        tasks += i64::from(kind == "t");
        hash.update(json!([kind, id, stamp]).to_string().as_bytes());
    }
    Ok(json!({"space_id":space,"name":name,"lists":lists,"tasks":tasks,"revision":hex::encode(hash.finish().as_ref())}))
}

pub async fn rename_space(db: &mut Db, actor: &Actor, space: &str, name: &str) -> Result<String> {
    space_preview(db, actor, space).await?;
    let name = py::clean(name, LIST_NAME_MAX);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    db.execute("UPDATE spaces SET name=? WHERE id=?", params![name, space])
        .await?;
    Ok(name)
}

pub struct RemovedSpace {
    pub recipients: Vec<(String, String)>,
    pub lists: Vec<DeletedList>,
}

pub async fn delete_space(db: &mut Db, actor: &Actor, space: &str, name: &str, revision: &str) -> Result<RemovedSpace> {
    let mut tx = db.begin().await?;
    lock_space(&mut tx, space).await?;
    let current = space_preview(&mut tx, actor, space).await?;
    if current["name"] != name || current["revision"] != revision {
        return Err(invalid("revision", "workspace changed"));
    }
    let mut recipients: Vec<_> = members(&mut tx, space)
        .await?
        .into_iter()
        .map(|p| (p, space.to_owned()))
        .collect();
    let query = format!(
        "SELECT id,updated_ms FROM lists WHERE space_id=? ORDER BY id{}",
        tx.for_update()
    );
    let lists: Vec<(String, i64)> = tx.query_map(&query, [space], |r| Ok((r.get(0)?, r.get(1)?))).await?;
    let mut removed = Vec::new();
    for (id, stamp) in lists {
        let there = guests(&mut tx, &id).await?;
        recipients.extend(there.into_iter().map(|p| (p, format!("board:{id}"))));
        let at = now_ms().max(stamp.saturating_add(1));
        removed.push(erase_list(&mut tx, &id, space.to_string(), at).await?);
    }
    tx.execute("DELETE FROM person_invites WHERE space_id=?", [space])
        .await?;
    tx.execute("DELETE FROM spaces WHERE id=?", [space]).await?;
    tx.commit().await?;
    Ok(RemovedSpace {
        recipients,
        lists: removed,
    })
}

/// The caller owns `space` (to change who is in it).
async fn owns(db: &mut Db, actor: &Actor, space: &str) -> Result<()> {
    let role = readable(db, actor, space, "space").await?;
    if !actor.write {
        return Err(Error::Scope);
    }
    if role != Role::Owner {
        return Err(Error::Forbidden("only the space's owners change who is in it".into()));
    }
    Ok(())
}

async fn owners(db: &mut Db, space: &str) -> Result<i64> {
    Ok(db
        .query_row(
            "SELECT COUNT(*) FROM space_members WHERE space_id = ? AND role = 'owner'",
            [space],
            |row| row.get(0),
        )
        .await?)
}

/// Whether `person` is in some space with `user`: the people `user` may put in a space or invite by id. Anyone
/// else, and an id of no one, are refused alike (`NotFound("person")`), so ids cannot be probed.
async fn shares_a_space(db: &mut Db, user: &str, person: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 FROM space_members a JOIN space_members b ON b.space_id = a.space_id
              WHERE a.user_id = ? AND b.user_id = ? LIMIT 1",
            params![user, person],
            |_| Ok(()),
        )
        .await
        .optional()?
        .is_some())
}

/// Puts a person in a space with a role, or changes their role there: whether they are new to it. Only someone
/// who already shares a space with `actor` (a member of this one included); anyone else is not found.
pub async fn set_member(db: &mut Db, actor: &Actor, space: &str, person: &str, role_name: &str) -> Result<bool> {
    let mut tx = db.begin().await?;
    lock_space(&mut tx, space).await?;
    owns(&mut tx, actor, space).await?;
    let role = match role_name {
        "owner" | "editor" | "viewer" => role_name,
        _ => return Err(invalid("role", "owner, editor or viewer")),
    };
    if !shares_a_space(&mut tx, &actor.user_id, person).await? {
        return Err(Error::NotFound("person"));
    }
    let before = self::role(&mut tx, person, space).await?;
    if before == Some(Role::Owner) && role != "owner" && owners(&mut tx, space).await? == 1 {
        return Err(invalid("role", "a space keeps at least one owner"));
    }
    tx.execute(
        "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?) \
         ON CONFLICT(space_id, user_id) DO UPDATE SET role = excluded.role",
        params![space, person, role],
    )
    .await?;
    tx.commit().await?;
    Ok(before.is_none())
}

/// Changes the role of someone already in a space (or a guest of `board:<list>`); no one is put in by it. On a cloud
/// hub people come in only by accepting an invitation.
pub async fn change_role(db: &mut Db, actor: &Actor, space: &str, person: &str, role_name: &str) -> Result<()> {
    if let Some(list) = space.strip_prefix("board:") {
        return change_guest(db, actor, list, person, role_name).await;
    }
    owns(db, actor, space).await?;
    if role(db, person, space).await?.is_none() {
        return Err(if shares_a_space(db, &actor.user_id, person).await? {
            invalid(
                "person_id",
                "not in the space yet: invite them, they join once they accept",
            )
        } else {
            Error::NotFound("person")
        });
    }
    set_member(db, actor, space, person, role_name).await.map(|_| ())
}

/// The space's owner gives a board's guest another role.
async fn change_guest(db: &mut Db, actor: &Actor, list: &str, person: &str, role_name: &str) -> Result<()> {
    let board = list_row(db, list).await?.ok_or(Error::NotFound("space"))?;
    owns(db, actor, &board.space_id).await?;
    if !matches!(role_name, "editor" | "viewer") {
        return Err(invalid("role", "editor or viewer"));
    }
    let changed = db
        .execute(
            "UPDATE board_access SET role = ? WHERE list_id = ? AND user_id = ? AND accepted = 1",
            params![role_name, list, person],
        )
        .await?;
    if changed == 0 {
        return Err(Error::NotFound("member"));
    }
    Ok(())
}

/// Takes a guest off a board (an owner of its space does it, or the guest leaves): the board's tasks that had them
/// assigned, as they are now.
async fn remove_guest(db: &mut Db, actor: &Actor, list: &str, person: &str) -> Result<Vec<Task>> {
    let mut tx = db.begin().await?;
    let board = list_row(&mut tx, list).await?.ok_or(Error::NotFound("space"))?;
    if person != actor.user_id {
        owns(&mut tx, actor, &board.space_id).await?;
    } else if !actor.write {
        return Err(Error::Scope);
    }
    let gone = tx
        .execute(
            "DELETE FROM board_access WHERE list_id = ? AND user_id = ? AND accepted = 1",
            [list, person],
        )
        .await?;
    if gone == 0 {
        return Err(Error::NotFound("member"));
    }
    void_mailed_invites(&mut tx, &board.space_id, Some(list), person).await?;
    crate::agents::left(&mut tx, person, &format!("board:{list}")).await?;
    let tasks = tasks_to_change(&mut tx, "list_id = ? AND deleted = 0", params![list]).await?;
    let changed = unassign(&mut tx, tasks, person).await?;
    tx.commit().await?;
    Ok(changed)
}

/// `person` taken off these tasks: those that had them, as they are now.
async fn unassign(db: &mut Db, tasks: Vec<Task>, person: &str) -> Result<Vec<Task>> {
    let mut changed = Vec::new();
    for mut task in tasks {
        if remove_step_owner(&mut task, person) || task.assignees.iter().any(|assigned| assigned == person) {
            task.assignees.retain(|assigned| assigned != person);
            task.touched();
            save(db, &task).await?;
            changed.push(task);
        }
    }
    Ok(changed)
}

/// Tasks about to be changed together, in one order for everyone who does that (two never wait for each other).
async fn tasks_to_change(tx: &mut Db, filter: &str, args: Vec<crate::db::Val>) -> Result<Vec<Task>> {
    let query = format!("SELECT * FROM tasks WHERE {filter} ORDER BY id{}", tx.for_update());
    Ok(tx.query_map(&query, args, task_of).await?)
}

const SPACE_INVITE_MS: i64 = 7 * 24 * 3600 * 1000;

fn space_invite_wire(row: &Row) -> crate::db::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>(0)?, "space_id": row.get::<_, String>(1)?,
        "person_id": row.get::<_, String>(2)?, "invited_by": row.get::<_, String>(3)?,
        "role": row.get::<_, String>(4)?, "expires_ms": row.get::<_, i64>(5)?,
        "space_name": row.get::<_, String>(6)?,
    }))
}

/// Invite a person who already shares a space with `actor`, without changing membership until they accept.
pub async fn create_space_invite(
    db: &mut Db,
    actor: &Actor,
    space: &str,
    person: &str,
    role_name: &str,
) -> Result<Value> {
    owns(db, actor, space).await?;
    if !matches!(role_name, "editor" | "viewer") {
        return Err(invalid("role", "editor or viewer"));
    }
    // No one unknown to the inviter is sent invites (others come by email), and ids cannot be probed.
    if !shares_a_space(db, &actor.user_id, person).await? {
        return Err(Error::NotFound("person"));
    }
    if role(db, person, space).await?.is_some() {
        return Err(invalid("person_id", "already a space member"));
    }
    let id = crate::random::id();
    let expires_ms = now_ms() + SPACE_INVITE_MS;
    db.execute(
        "INSERT INTO space_invites (id, space_id, person_id, invited_by, role, expires_ms)
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(space_id, person_id) DO UPDATE SET
         id=excluded.id, invited_by=excluded.invited_by, role=excluded.role, expires_ms=excluded.expires_ms",
        params![id, space, person, actor.user_id, role_name, expires_ms],
    )
    .await?;
    Ok(db
        .query_row(
            "SELECT i.id, i.space_id, i.person_id, i.invited_by, i.role, i.expires_ms, s.name
           FROM space_invites i JOIN spaces s ON s.id=i.space_id WHERE i.id=?",
            [id],
            space_invite_wire,
        )
        .await?)
}

/// Only invitations addressed to this person, issued by a current owner.
pub async fn space_invites(db: &mut Db, actor: &Actor) -> Result<Vec<Value>> {
    let query = "SELECT i.id, i.space_id, i.person_id, i.invited_by, i.role, i.expires_ms, s.name
         FROM space_invites i JOIN spaces s ON s.id=i.space_id
         JOIN space_members m ON m.space_id=i.space_id AND m.user_id=i.invited_by AND m.role='owner'
         WHERE i.person_id=? AND i.expires_ms>? ORDER BY i.expires_ms, i.id";
    let mut pending: Vec<_> = db
        .query_map(query, params![actor.user_id, now_ms()], space_invite_wire)
        .await?;
    pending.extend(board_invites(db, &actor.user_id).await?);
    Ok(pending)
}

/// Consume a live invitation atomically; never overwrite a role assigned since issuance.
pub async fn accept_space_invite(db: &mut Db, actor: &Actor, id: &str) -> Result<(String, bool)> {
    if !actor.write {
        return Err(Error::Scope);
    }
    if id.starts_with("board:") {
        return accept_board(db, actor, id).await;
    }
    let mut tx = db.begin().await?;
    let (space, new_role): (String, String) = tx
        .query_row(
            "SELECT i.space_id, i.role FROM space_invites i JOIN space_members m
         ON m.space_id=i.space_id AND m.user_id=i.invited_by AND m.role='owner'
         WHERE i.id=? AND i.person_id=? AND i.expires_ms>?",
            params![id, actor.user_id, now_ms()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await
        .optional()?
        .ok_or(Error::NotFound("invite"))?;
    // Used or revoked by another request meanwhile: it is not there any more.
    if tx.execute("DELETE FROM space_invites WHERE id=?", [id]).await? == 0 {
        return Err(Error::NotFound("invite"));
    }
    let new = tx
        .execute(
            "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?)
         ON CONFLICT(space_id, user_id) DO NOTHING",
            params![space, actor.user_id, new_role],
        )
        .await?
        > 0;
    tx.commit().await?;
    Ok((space, new))
}

/// Revoke a pending invitation as a current owner.
pub async fn revoke_space_invite(db: &mut Db, actor: &Actor, id: &str) -> Result<()> {
    if id.starts_with("board:") {
        let (space, list, person): (String, String, String) = db
            .query_row(
                "SELECT l.space_id,l.id,a.user_id FROM board_access a JOIN lists l ON a.list_id=l.id
                 WHERE a.id=? AND a.accepted=0",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .await
            .optional()?
            .ok_or(Error::NotFound("invite"))?;
        owns(db, actor, &space).await?;
        void_mailed_invites(db, &space, Some(&list), &person).await?;
        db.execute("DELETE FROM board_access WHERE id=?", [id]).await?;
        return Ok(());
    }
    let space: String = db
        .query_row("SELECT space_id FROM space_invites WHERE id=?", [id], |row| row.get(0))
        .await
        .optional()?
        .ok_or(Error::NotFound("invite"))?;
    owns(db, actor, &space).await?;
    db.execute("DELETE FROM space_invites WHERE id=?", [id]).await?;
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
pub async fn queue_email_invite(
    db: &mut Db,
    actor: &Actor,
    shared: Shared<'_>,
    email: &str,
    role: &str,
    app_url: Option<&str>,
    queue: Option<&InviteMailSink>,
) -> Result<()> {
    let queue = queue.ok_or_else(|| invalid("mail_unavailable", "no email provider configured"))?;
    let (space, list, place) = match shared {
        Shared::Space(space) => {
            owns(db, actor, space).await?;
            let name: String = db
                .query_row("SELECT name FROM spaces WHERE id=?", [space], |r| r.get(0))
                .await?;
            (space.to_owned(), None, name)
        }
        Shared::List(list) => {
            let board = list_row(db, list).await?.ok_or(Error::NotFound("list"))?;
            owns(db, actor, &board.space_id).await?;
            if board.is_default || is_personal(db, &board.space_id, &actor.user_id).await? {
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
    if let (Some(list), Some(person)) = (list, person_by_email(db, &kept).await?)
        && list_role(db, &person, list).await?.is_some()
    {
        return Ok(()); // they have it already
    }
    let now = now_ms();
    let day = now - 24 * 3600 * 1000;
    let mut tx = db.begin().await?;
    // Counted one at a time, so that many at once do not all find room.
    tx.exclusive("ondaero-hub-mailed-invites").await?;
    forget_mailed_invites(&mut tx).await?;
    for (column, value, most) in [
        ("invited_by", &actor.user_id, MAILS_PER_INVITER),
        ("email", &kept, MAILS_PER_ADDRESS),
    ] {
        let query = format!("SELECT COUNT(*) FROM email_space_invites WHERE {column}=? AND created_ms>?");
        let mailed: i64 = tx.query_row(&query, params![value, day], |r| r.get(0)).await?;
        if mailed >= most {
            return Err(invalid("mail_rate_limit", "too many invitations"));
        }
    }
    let code = crate::joining::code_of(MAIL_CODE_LENGTH);
    let hash = mailed_hash(&code);
    tx.execute(
        "INSERT INTO email_space_invites (code_hash,space_id,list_id,email,invited_by,role,created_ms,expires_ms)
         VALUES (?,?,?,?,?,?,?,?)",
        params![hash, space, list, kept, actor.user_id, role, now, now + SPACE_INVITE_MS],
    )
    .await?;
    // Publish only once the claim is durable. A full/closed provider queue has not
    // taken ownership of the code, so invalidate that unused hash immediately.
    tx.commit().await?;
    // In the language of who reads it, if they have an account, else of who invites.
    let reader = match person_by_email(db, &kept).await? {
        Some(person) => person_lang(db, &person).await?,
        None => None,
    };
    let lang = match reader {
        Some(lang) => lang,
        None => person_lang(db, &actor.user_id).await?.unwrap_or_default(),
    };
    // After `#`: the code stays in the browser, out of every server's log and of `Referer`.
    let link = app_url.map(|url| format!("{url}/join#{code}"));
    let mail = InviteMail {
        code: &crate::joining::shown(&code),
        link: link.as_deref(),
        inviter: &mailed_name(&user_name(db, &actor.user_id).await?.unwrap_or_default()),
        place: &mailed_name(&place),
        list: list.is_some(),
        lang,
    };
    if !queue(&email, &mail) {
        db.execute("DELETE FROM email_space_invites WHERE code_hash=?", [&hash])
            .await?;
        return Err(invalid("mail_failed", "email could not be queued"));
    }
    db.execute(
        "UPDATE email_space_invites SET used_ms=?1 WHERE used_ms IS NULL AND email=?2 AND space_id=?3 AND (list_id=?4 OR (?4 IS NULL AND list_id IS NULL))
         AND code_hash<>?5",
        params![now, kept, space, list, hash],
    ).await?;
    Ok(())
}

/// Mailed invitations that ran out go, with their addresses.
pub async fn forget_mailed_invites(db: &mut Db) -> Result<()> {
    db.execute("DELETE FROM email_space_invites WHERE expires_ms < ?", [now_ms()])
        .await?;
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

pub async fn mailed_invite(db: &mut Db, code: &str) -> Result<MailedInvite> {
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
    .await
    .optional()?
    .ok_or(Error::NotFound("invite"))
}

/// Uses a mailed invitation up for the caller: the space they are in now (`board:<list>` for one list), and whether
/// they were not before.
pub async fn claim_email_invite(db: &mut Db, actor: &Actor, code: &str) -> Result<(String, bool)> {
    if !actor.write {
        return Err(Error::Scope);
    }
    let mut tx = db.begin().await?;
    let invite = mailed_invite(&mut tx, code).await?;
    // It lets one person in: of two who use it at once, the second finds it used.
    let used = tx
        .execute(
            "UPDATE email_space_invites SET used_ms=? WHERE code_hash=? AND used_ms IS NULL",
            params![now_ms(), invite.hash],
        )
        .await?;
    if used == 0 {
        return Err(Error::NotFound("invite"));
    }
    let (place, new) = match &invite.list {
        None => {
            let new = tx
                .execute(
                    "INSERT INTO space_members (space_id,user_id,role) VALUES (?,?,?)
                 ON CONFLICT(space_id,user_id) DO NOTHING",
                    params![invite.space, actor.user_id, invite.role],
                )
                .await?
                > 0;
            (invite.space.clone(), new)
        }
        // In the whole space already.
        Some(_) if self::role(&mut tx, &actor.user_id, &invite.space).await?.is_some() => (invite.space.clone(), false),
        Some(list) => {
            let new = list_role(&mut tx, &actor.user_id, list).await?.is_none();
            if new {
                tx.execute(
                    "INSERT INTO board_access(id,list_id,user_id,invited_by,role,expires_ms,accepted)
                     SELECT ?1,list_id,?2,invited_by,role,expires_ms,1 FROM email_space_invites WHERE code_hash=?3
                     ON CONFLICT(list_id,user_id) DO UPDATE SET role=excluded.role,invited_by=excluded.invited_by,
                     accepted=1",
                    params![format!("board:{}", crate::random::id()), actor.user_id, invite.hash],
                )
                .await?;
            }
            (format!("board:{list}"), new)
        }
    };
    tx.commit().await?;
    Ok((place, new))
}

/// Someone taken out of a space (or off one list): the invitations mailed to them before no longer let them in.
async fn void_mailed_invites(db: &mut Db, space: &str, list: Option<&str>, person: &str) -> Result<()> {
    db.execute(
        "UPDATE email_space_invites SET used_ms=?1 WHERE used_ms IS NULL AND space_id=?2
         AND (?3 IS NULL OR list_id=?3) AND email=(SELECT lower(email) FROM users WHERE id=?4)",
        params![now_ms(), space, list, person],
    )
    .await?;
    Ok(())
}

/// Takes a person out of a space (an owner does it, or they leave): the tasks that had them assigned, as they
/// are now.
pub async fn remove_member(db: &mut Db, actor: &Actor, space: &str, person: &str) -> Result<Vec<Task>> {
    if let Some(list) = space.strip_prefix("board:") {
        return remove_guest(db, actor, list, person).await;
    }
    let mut tx = db.begin().await?;
    lock_space(&mut tx, space).await?;
    if person != actor.user_id {
        owns(&mut tx, actor, space).await?;
    } else {
        readable(&mut tx, actor, space, "space").await?;
        if !actor.write {
            return Err(Error::Scope);
        }
    }
    let role = self::role(&mut tx, person, space)
        .await?
        .ok_or(Error::NotFound("member"))?;
    if role == Role::Owner && owners(&mut tx, space).await? == 1 {
        return Err(invalid("person_id", "a space keeps at least one owner"));
    }
    if is_personal(&mut tx, space, person).await? {
        return Err(invalid("person_id", "a person keeps their own space"));
    }
    void_mailed_invites(&mut tx, space, None, person).await?;
    tx.execute(
        "DELETE FROM space_members WHERE space_id = ? AND user_id = ?",
        params![space, person],
    )
    .await?;
    crate::agents::left(&mut tx, person, space).await?;
    let tasks = tasks_to_change(&mut tx, "space_id = ? AND deleted = 0", params![space]).await?;
    let changed = unassign(&mut tx, tasks, person).await?;
    tx.commit().await?;
    Ok(changed)
}

/// A space of the person's own (made with them, with a default list) that they own.
async fn is_personal(db: &mut Db, space: &str, person: &str) -> Result<bool> {
    let defaults: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM lists WHERE space_id = ? AND is_default = 1",
            [space],
            |row| row.get(0),
        )
        .await?;
    Ok(defaults > 0 && self::role(db, person, space).await? == Some(Role::Owner))
}

/// Everyone on this hub (to put in a space): `{id, name}`.
pub async fn people(db: &mut Db) -> Result<Vec<Value>> {
    let query = "SELECT id, name FROM users ORDER BY created_ms, rowid";
    let rows = db
        .query_map(query, (), |row| {
            Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
        })
        .await?;
    Ok(rows)
}

/// The people `user` knows on a cloud hub: themselves and everyone in a space with them, `{id, name}`.
pub async fn people_of(db: &mut Db, user: &str) -> Result<Vec<Value>> {
    let query = "SELECT id, name FROM users WHERE id = ?1 OR id IN \
         (SELECT b.user_id FROM space_members a JOIN space_members b ON b.space_id = a.space_id WHERE a.user_id = ?1) \
         ORDER BY created_ms, rowid";
    let rows = db
        .query_map(query, [user], |row| {
            Ok(json!({"id": row.get::<_, String>(0)?, "name": row.get::<_, String>(1)?}))
        })
        .await?;
    Ok(rows)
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
pub async fn me_wire(db: &mut Db, person: &str) -> Result<Value> {
    let (name, email) = db
        .query_row("SELECT name, email FROM users WHERE id = ?", [person], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .await
        .optional()?
        .unwrap_or_default();
    Ok(json!({"person_id": person, "name": name, "email": email}))
}

/// The language of a person's e-mails, as their app last said: `None` when it never did.
pub async fn person_lang(db: &mut Db, person: &str) -> Result<Option<crate::letter::Lang>> {
    let kept: Option<String> = db
        .query_row("SELECT lang FROM users WHERE id = ?", [person], |row| row.get(0))
        .await
        .optional()?
        .flatten();
    Ok(kept.as_deref().and_then(crate::letter::Lang::parse))
}

/// Keeps `lang` as the language of a person's e-mails.
pub async fn set_person_lang(db: &mut Db, person: &str, lang: crate::letter::Lang) -> Result<()> {
    db.execute("UPDATE users SET lang = ? WHERE id = ?", params![lang.code(), person])
        .await?;
    Ok(())
}

/// The person whose e-mail this is (any case).
pub async fn person_by_email(db: &mut Db, email: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT id FROM users WHERE lower(email) = lower(?) LIMIT 1",
            [email],
            |row| row.get(0),
        )
        .await
        .optional()?)
}

/// Changes a person's name and e-mail (`None`: as it is; an e-mail of `""` removes it): who they are now. A name
/// or an address that does not pass is `invalid`; an address of someone else's is `EmailTaken`.
pub async fn set_profile(db: &mut Db, person: &str, name: Option<&str>, email: Option<&str>) -> Result<Value> {
    let name = name.map(person_name).transpose()?;
    let email = match email.map(str::trim) {
        None => None,
        Some("") => Some(None),
        Some(text) => Some(Some(
            clean_email(text).ok_or_else(|| invalid("email", "not an e-mail address"))?,
        )),
    };
    // A savepoint inside a caller's transaction: an address refused there leaves the rest of it as it was.
    let mut tx = db.begin().await?;
    if user_name(&mut tx, person).await?.is_none() {
        return Err(Error::NotFound("person"));
    }
    if let Some(Some(email)) = &email
        && person_by_email(&mut tx, email)
            .await?
            .is_some_and(|other| other != person)
    {
        return Err(Error::EmailTaken);
    }
    if let Some(email) = &email {
        tx.execute("UPDATE users SET email = ? WHERE id = ?", params![email, person])
            .await
            .map_err(taken)?;
    }
    if let Some(name) = &name {
        tx.execute("UPDATE users SET name = ? WHERE id = ?", params![name, person])
            .await?;
    }
    let me = me_wire(&mut tx, person).await?;
    tx.commit().await?;
    Ok(me)
}

/// A unique index refusing the row: the e-mail is someone else's.
fn taken(error: crate::db::Error) -> Error {
    if error.is_unique() {
        Error::EmailTaken
    } else {
        Error::Db(error)
    }
}

// Cloud accounts

/// A new cloud account: a person with this (verified) e-mail, a space and a list of their own, made in one go.
pub async fn add_account(db: &mut Db, name: &str, email: &str, time_zone: Option<&str>) -> Result<String> {
    let mut tx = db.begin().await?;
    let (person, _, _) = add_user(&mut tx, name).await?;
    tx.execute(
        "UPDATE users SET email = ?, created_via = 'signup', time_zone = ? WHERE id = ?",
        params![email, time_zone, person],
    )
    .await
    .map_err(taken)?;
    tx.commit().await?;
    Ok(person)
}

/// How the reviewers' account came (`users.created_via`).
const REVIEW: &str = "review";

/// The app stores' reviewers' account (`config::Review`), marked as such: their code opens no other.
pub async fn add_review_account(db: &mut Db, email: &str, time_zone: Option<&str>) -> Result<String> {
    let mut tx = db.begin().await?;
    let person = add_account(&mut tx, "Reviewer", email, time_zone).await?;
    tx.execute("UPDATE users SET created_via = ? WHERE id = ?", [REVIEW, &person])
        .await?;
    tx.commit().await?;
    Ok(person)
}

pub async fn is_review_account(db: &mut Db, person: &str) -> Result<bool> {
    let via: Option<String> = db
        .query_row("SELECT created_via FROM users WHERE id = ?", [person], |row| row.get(0))
        .await?;
    Ok(via.as_deref() == Some(REVIEW))
}

/// An IANA time zone this hub knows (`Europe/Kyiv`).
pub fn valid_time_zone(name: &str) -> bool {
    name.len() <= 64 && jiff::tz::TimeZone::get(name).is_ok()
}

/// A person's own time zone, from their device: kept unless they chose one themselves.
pub async fn set_time_zone(db: &mut Db, person: &str, zone: &str) -> Result<()> {
    if !valid_time_zone(zone) {
        return Err(invalid("tz", "an IANA time zone"));
    }
    db.execute(
        "UPDATE users SET time_zone = ? WHERE id = ? AND time_zone_chosen = 0",
        params![zone, person],
    )
    .await?;
    Ok(())
}

/// The person chooses their time zone; `None`: again as their devices say.
pub async fn choose_time_zone(db: &mut Db, person: &str, zone: Option<&str>) -> Result<()> {
    if zone.is_some_and(|zone| !valid_time_zone(zone)) {
        return Err(invalid("time_zone", "an IANA time zone, such as Europe/Kyiv"));
    }
    db.execute(
        "UPDATE users SET time_zone = COALESCE(?, time_zone), time_zone_chosen = ? WHERE id = ?",
        params![zone, i64::from(zone.is_some()), person],
    )
    .await?;
    Ok(())
}

/// A person's time zone and whose word it is: `chosen`, `device`, or `hub` when neither is known.
pub async fn person_zone(db: &mut Db, hub: &Clock, person: &str) -> Result<(Clock, &'static str)> {
    let kept: Option<(Option<String>, i64)> = db
        .query_row(
            "SELECT time_zone, time_zone_chosen FROM users WHERE id = ?",
            [person],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await
        .optional()?;
    Ok(match kept {
        Some((Some(zone), chosen)) if valid_time_zone(&zone) => {
            (hub.in_zone(Some(&zone)), if chosen != 0 { "chosen" } else { "device" })
        }
        _ => (hub.clone(), "hub"),
    })
}

/// The clock a person reads: in their own time zone, else the hub's.
pub async fn clock_of(db: &mut Db, hub: &Clock, person: &str) -> Result<Clock> {
    Ok(person_zone(db, hub, person).await?.0)
}

/// Whether the operator blocked the person (`users.disabled_ms`).
pub async fn disabled(db: &mut Db, person: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT disabled_ms IS NOT NULL FROM users WHERE id = ?",
            [person],
            |row| row.get::<_, bool>(0),
        )
        .await
        .optional()?
        .unwrap_or(false))
}

/// Whether the person owns the hub: its first person ("Owner"), or anyone with an owner device.
pub async fn owns_hub(db: &mut Db, person: &str) -> Result<bool> {
    Ok(db
        .query_row(
            "SELECT 1 WHERE ? = (SELECT id FROM users ORDER BY created_ms, rowid LIMIT 1) \
             OR EXISTS (SELECT 1 FROM devices WHERE user_id = ?1 AND role = 'owner')",
            [person],
            |_| Ok(()),
        )
        .await
        .optional()?
        .is_some())
}

// Invitations of new people: a code that brings a new person's first device in at once

/// A person invite lasts this long.
pub const PERSON_INVITE_MS: i64 = 7 * 24 * 3600 * 1000;

/// A pending person invite, as hub owners list it (never its code).
fn person_invite_wire(row: &Row) -> crate::db::Result<Value> {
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
pub async fn new_person(db: &mut Db, actor: &Actor, hub_owner: bool, fields: &Object) -> Result<NewPerson> {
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
        Some(space) => owns(db, actor, space).await?,
        None if !hub_owner => return Err(Error::Forbidden("only a hub owner invites people".into())),
        None => {}
    }
    if let Some(email) = &email
        && person_by_email(db, email).await?.is_some()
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
pub async fn add_person_invite(db: &mut Db, actor: &Actor, new: &NewPerson, proof_hash: &str) -> Result<Value> {
    let now = now_ms();
    db.execute("DELETE FROM person_invites WHERE expires_ms <= ?", [now])
        .await?;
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
    )
    .await?;
    Ok(json!({"id": id, "expires_ms": expires_ms}))
}

/// The pending person invites: all of them to a hub owner, else those the person made.
pub async fn person_invites(db: &mut Db, actor: &Actor, hub_owner: bool) -> Result<Vec<Value>> {
    let query = "SELECT i.*, s.name AS space_name FROM person_invites i LEFT JOIN spaces s ON s.id = i.space_id \
         WHERE i.expires_ms > ? AND (? = 1 OR i.invited_by = ?) ORDER BY i.created_ms, i.id";
    Ok(db
        .query_map(query, params![now_ms(), hub_owner, actor.user_id], person_invite_wire)
        .await?)
}

/// Revokes a person invite: a hub owner any, anyone else only their own (others are not found).
pub async fn revoke_person_invite(db: &mut Db, actor: &Actor, hub_owner: bool, id: &str) -> Result<()> {
    let gone = db
        .execute(
            "DELETE FROM person_invites WHERE id = ? AND (? = 1 OR invited_by = ?)",
            params![id, hub_owner, actor.user_id],
        )
        .await?;
    if gone == 0 {
        return Err(Error::NotFound("invite"));
    }
    Ok(())
}

/// Uses up the live person invite whose proof hashes to `proof_hash`: the new person (with a space and a list of
/// their own, and their e-mail unless someone took it meanwhile), and the space it puts them in, if its inviter
/// still owns it. `None`: no such invite.
pub async fn take_person_invite(db: &mut Db, proof_hash: &str) -> Result<Option<(String, Option<String>)>> {
    let mut tx = db.begin().await?;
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
        .await
        .optional()?;
    let Some((id, name, email, space, role, by)) = found else {
        return Ok(None);
    };
    // It makes one person: of two who use it at once, the second finds it gone.
    if tx.execute("DELETE FROM person_invites WHERE id = ?", [&id]).await? == 0 {
        return Ok(None);
    }
    let (person, _, _) = add_user(&mut tx, &name).await?;
    if let Some(email) = &email {
        // An address someone else took meanwhile is left out.
        match set_profile(&mut tx, &person, None, Some(email)).await {
            Ok(_) | Err(Error::EmailTaken) => {}
            Err(error) => return Err(error),
        }
    }
    let space = match space {
        Some(space) if self::role(&mut tx, &by, &space).await? == Some(Role::Owner) => {
            tx.execute(
                "INSERT INTO space_members (space_id, user_id, role) VALUES (?, ?, ?) \
                 ON CONFLICT(space_id, user_id) DO NOTHING",
                params![space, person, role],
            )
            .await?;
            Some(space)
        }
        _ => None,
    };
    tx.commit().await?;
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
pub(crate) fn columns_of_text(text: Option<String>) -> Vec<Column> {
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

fn list_of(row: &Row) -> crate::db::Result<List> {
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
async fn set_columns(db: &mut Db, list: &mut List, columns: Vec<Column>) -> Result<Vec<Task>> {
    list.columns = columns;
    let first = list.columns.first().map(|column| column.id.clone());
    let mut moved = Vec::new();
    let found = tasks_to_change(
        db,
        "list_id = ? AND deleted = 0 AND column_id IS NOT NULL",
        params![list.id],
    )
    .await?;
    for mut task in found {
        if task.column_id.as_deref().is_some_and(|id| !list.has_column(id)) {
            task.column_id = first.clone();
            task.touched();
            save(db, &task).await?;
            moved.push(task);
        }
    }
    Ok(moved)
}

async fn write_columns(db: &mut Db, list: &List) -> Result<()> {
    db.execute(
        "UPDATE lists SET columns = ? WHERE id = ?",
        params![list.columns_wire().to_string(), list.id],
    )
    .await?;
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
pub async fn update_list(
    db: &mut Db,
    actor: &Actor,
    id: &str,
    name: Option<&str>,
    columns: Option<&Value>,
) -> Result<ListChanged> {
    let mut tx = db.begin().await?;
    let query = format!("SELECT * FROM lists WHERE id = ? AND deleted = 0{}", tx.for_update());
    let mut list = tx
        .query_row(&query, [id], list_of)
        .await
        .optional()?
        .ok_or(Error::NotFound("list"))?;
    write_board(&mut tx, actor, &list.id).await?;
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
    let moved = match columns {
        Some(columns) => set_columns(&mut tx, &mut list, columns).await?,
        None => Vec::new(),
    };
    list.updated_ms = now_ms().max(list.updated_ms + 1);
    tx.execute(
        "UPDATE lists SET name = ?, updated_ms = ? WHERE id = ?",
        params![list.name, list.updated_ms, list.id],
    )
    .await?;
    write_columns(&mut tx, &list).await?;
    tx.commit().await?;
    Ok(ListChanged { list, moved })
}

async fn list_row(db: &mut Db, id: &str) -> Result<Option<List>> {
    Ok(db
        .query_row("SELECT * FROM lists WHERE id = ? AND deleted = 0", [id], list_of)
        .await
        .optional()?)
}

/// `list_row` for a task about to be put there: the list is not deleted before this transaction ends.
async fn list_to_fill(tx: &mut Db, id: &str) -> Result<Option<List>> {
    let query = format!("SELECT * FROM lists WHERE id = ? AND deleted = 0{}", tx.for_share());
    Ok(tx.query_row(&query, [id], list_of).await.optional()?)
}

/// The lists a person sees, space by space.
pub async fn lists_of(db: &mut Db, user: &str) -> Result<Vec<List>> {
    let query = format!(
        "SELECT l.*,m.space_id AS visible_space FROM lists l JOIN {} m ON m.list_id=l.id \
         JOIN spaces s ON s.id = l.space_id WHERE m.user_id = ? AND l.deleted = 0 \
         ORDER BY s.created_ms, s.rowid, l.position, l.created_ms, l.rowid",
        lists_view(user)
    );
    Ok(db
        .query_map(&query, [user], |r| {
            let mut l = list_of(r)?;
            l.space_id = r.get("visible_space")?;
            Ok(l)
        })
        .await?)
}

/// Where a task goes when no list is named: the first list of the first space the person owns.
async fn default_list(db: &mut Db, user: &str) -> Result<List> {
    let found = db
        .query_row(
            "SELECT l.* FROM lists l JOIN space_members m ON m.space_id = l.space_id JOIN spaces s ON s.id = l.space_id \
             WHERE m.user_id = ? AND m.role IN ('owner', 'editor') AND l.deleted = 0 \
             ORDER BY CASE m.role WHEN 'owner' THEN 0 ELSE 1 END, s.created_ms, l.is_default DESC, l.position, l.created_ms LIMIT 1",
            [user],
            list_of,
        ).await
        .optional()?;
    found.ok_or_else(|| invalid("list_id", "you have no list to put a task in"))
}

pub async fn list_lists(db: &mut Db, actor: &Actor) -> Result<Vec<Value>> {
    let spaces = spaces(db, &actor.eyes).await?;
    let counts = format!(
        "SELECT t.list_id, COUNT(*) FROM tasks t JOIN {} a ON a.list_id = t.list_id \
         WHERE a.user_id = ? AND t.deleted = 0 AND t.done = 0 GROUP BY t.list_id",
        lists_view(&actor.eyes)
    );
    let open: std::collections::HashMap<String, i64> = db
        .query_map(&counts, [&actor.eyes], |row| Ok((row.get(0)?, row.get(1)?)))
        .await?
        .into_iter()
        .collect();
    let mut out = Vec::new();
    for list in lists_of(db, &actor.eyes).await? {
        let (space_name, role) = spaces
            .iter()
            .find(|(id, _, _)| *id == list.space_id)
            .map(|(_, name, role)| (name.clone(), *role))
            .unwrap_or((String::new(), Role::Viewer));
        out.push(json!({
            "id": list.id, "name": list.name, "space_id": list.space_id, "space_name": space_name,
            "role": role.name(), "default": list.is_default, "open_tasks": open.get(&list.id).copied().unwrap_or(0),
            "columns": list.columns_wire(),
        }));
    }
    Ok(out)
}

pub async fn create_list(db: &mut Db, actor: &Actor, name: &str, space: Option<&str>) -> Result<List> {
    let name = py::clean(name, LIST_NAME_MAX);
    if name.is_empty() {
        return Err(invalid("name", "a name is needed"));
    }
    let space = match space {
        Some(space) => space.to_string(),
        None => default_list(db, &actor.user_id).await?.space_id,
    };
    writable(db, actor, &space, "space").await?;
    let now = now_ms();
    let position: i64 = db
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM lists WHERE space_id = ?",
            [&space],
            |row| row.get(0),
        )
        .await?;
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
    ).await?;
    Ok(list)
}

/// A list named exactly so (letter case aside) among those the caller sees.
pub async fn list_named(db: &mut Db, actor: &Actor, name: &str) -> Result<List> {
    let wanted = name.trim().to_lowercase();
    let mut found: Vec<List> = lists_of(db, &actor.eyes)
        .await?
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
    /// Where it was put by hand among its list's tasks (`valid_rank`); `None`: where its making puts it.
    pub rank: Option<String>,
    pub version: i64,
}

fn int_column(row: &Row, name: &str) -> crate::db::Result<Option<i64>> {
    Ok(match row.get_ref(name)? {
        Cell::Null => None,
        Cell::Int(value) => Some(*value),
        Cell::Real(value) => Some(*value as i64),
        Cell::Text(text) => py::parse_int(text),
    })
}

fn text_column(row: &Row, name: &str) -> crate::db::Result<Option<String>> {
    Ok(match row.get_ref(name)? {
        Cell::Null => None,
        Cell::Text(text) => Some(text.clone()),
        Cell::Int(value) => Some(value.to_string()),
        Cell::Real(value) => Some(value.to_string()),
    })
}

/// A JSON array kept as text (none, or not one: empty).
fn json_column(row: &Row, name: &str) -> crate::db::Result<Vec<Value>> {
    Ok(match text_column(row, name)?.map(|text| serde_json::from_str(&text)) {
        Some(Ok(Value::Array(items))) => items,
        _ => Vec::new(),
    })
}

fn string_column(row: &Row, name: &str) -> crate::db::Result<Vec<String>> {
    Ok(json_column(row, name)?
        .into_iter()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect())
}

fn json_text(items: impl Into<Value>) -> String {
    items.into().to_string()
}

fn task_of(row: &Row) -> crate::db::Result<Task> {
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
        rank: text_column(row, "rank")?,
        version: int_column(row, "version")?.unwrap_or(1),
    })
}

/// A task kept (deleted or not), whoever may see it.
async fn task_row(db: &mut Db, id: &str) -> Result<Option<(Task, bool)>> {
    task_in(db, id, "").await
}

async fn task_in(db: &mut Db, id: &str, lock: &str) -> Result<Option<(Task, bool)>> {
    Ok(db
        .query_row(
            &format!("SELECT *, deleted AS gone FROM tasks WHERE id = ?{lock}"),
            [id],
            |row| Ok((task_of(row)?, int_column(row, "gone")?.unwrap_or(0) != 0)),
        )
        .await
        .optional()?)
}

/// `task_row` about to be changed on what it says: nobody else changes it before this transaction ends, nor makes a
/// task with this id if there is none.
async fn task_held(tx: &mut Db, id: &str) -> Result<Option<(Task, bool)>> {
    let lock = tx.for_update();
    let found = task_in(tx, id, lock).await?;
    if found.is_some() || !tx.postgres() {
        return Ok(found);
    }
    tx.exclusive(&format!("task:{id}")).await?;
    task_in(tx, id, lock).await
}

/// How the task is by now, if that is not how `known` (kept a moment ago) has it; and whether it is deleted. Only with
/// PostgreSQL: SQLite's one connection is still the caller's, nobody changed anything since.
pub async fn newer(db: &mut Db, known: &Task) -> Result<Option<(Task, bool)>> {
    if !db.postgres() {
        return Ok(None);
    }
    Ok(match task_row(db, &known.id).await? {
        None => Some((known.clone(), true)),
        Some((task, gone)) => (gone || task.version != known.version).then_some((task, gone)),
    })
}

// Public values are fixed. Never expose a private column label or id to website visitors.
pub(crate) fn idea_stage(name: &str) -> &'static str {
    match name.trim().to_lowercase().replace(['_', '-'], " ").as_str() {
        "в разработке" | "в работе" | "в процессе" | "in development" | "in progress" | "doing" => {
            "developing"
        }
        "тестирование" | "тесты" | "testing" | "test" | "qa" => "testing",
        "завершено" | "готово" | "сделано" | "выполнено" | "done" | "released" => {
            "released"
        }
        _ => "approved",
    }
}

pub(crate) struct IdeaBoards {
    inbox: String,
    community: String,
    dashboard: String,
    destination: String,
}

impl IdeaBoards {
    pub(crate) fn configured(c: &crate::config::Cloud) -> Option<Self> {
        if !c.roadmap_auto
            || c.roadmap.is_empty()
            || c.ideas_space.is_empty()
            || c.ideas_list.is_empty()
            || c.ideas_development_list.is_empty()
            || c.roadmap == c.ideas_space
        {
            return None;
        }
        Some(Self {
            inbox: c.ideas_list.clone(),
            community: c.ideas_space.clone(),
            dashboard: c.roadmap.clone(),
            destination: c.ideas_development_list.clone(),
        })
    }
}

// The caller holds the submission row lock. The move, new task and unique association commit together.
// A submission moved before approval is eligible only once its owner publishes the reviewed copy.
pub(crate) async fn start_development(db: &mut Db, actor: &Actor, task: &Task) -> Result<Option<Task>> {
    let Some(boards) = &db.idea_boards else { return Ok(None) };
    if task.list_id != boards.inbox || task.space_id != boards.community || task.done || task.column_id.is_none() {
        return Ok(None);
    }
    let (dashboard, destination) = (boards.dashboard.clone(), boards.destination.clone());
    let approved = db
        .query_row(
            "SELECT c.headline,c.description,l.columns FROM roadmap_cards c
         JOIN roadmap_ideas i ON i.task_id=c.task_id
         JOIN lists l ON l.id=c.list_id AND l.space_id=c.space_id
         JOIN spaces s ON s.id=l.space_id
         WHERE c.task_id=? AND c.list_id=? AND c.space_id=? AND l.deleted=0 AND s.name='Ondaero Community Ideas'
         AND NOT EXISTS (SELECT 1 FROM roadmap_development d WHERE d.idea_id=c.task_id)",
            [&task.id, &task.list_id, &task.space_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .await
        .optional()?;
    let Some((headline, description, columns)) = approved else {
        return Ok(None);
    };
    if !columns_of_text(columns)
        .iter()
        .any(|c| Some(&c.id) == task.column_id.as_ref() && idea_stage(&c.name) == "developing")
    {
        return Ok(None);
    }
    write_board(db, actor, &destination).await?;
    let sql = format!(
        "SELECT l.columns FROM lists l JOIN spaces s ON s.id=l.space_id
        WHERE l.id=? AND s.id=? AND s.name='Ondaero Development Dashboard' AND l.deleted=0{}",
        db.for_share()
    );
    let columns = db
        .query_row(&sql, [&destination, &dashboard], |r| r.get::<_, Option<String>>(0))
        .await
        .optional()?
        .ok_or(Error::NotFound("list"))?;
    let column = crate::work::column_for(&columns_of_text(columns), "in_progress")
        .ok_or_else(|| invalid("column_id", "development board needs an In Progress column"))?;
    let now = now_ms();
    let development = Task {
        id: crate::random::id(),
        title: title(&headline)?,
        note: note(&description)?,
        created_ms: now,
        updated_ms: now,
        created_by: actor.user_id.clone(),
        space_id: dashboard,
        list_id: destination,
        column_id: Some(column),
        version: 1,
        ..Task::default()
    };
    save(db, &development).await?;
    db.execute(
        "INSERT INTO roadmap_development(idea_id,development_id) VALUES(?,?)",
        [&task.id, &development.id],
    )
    .await?;
    Ok(Some(development))
}

// A pre-authorized link drives only completion and the inbox column. The initiating client
// never receives the companion task. Device notifications use each task's own audience.
async fn sync_idea_completion(db: &mut Db, before: &Task, task: &Task) -> Result<Option<Changed>> {
    let Some(boards) = &db.idea_boards else { return Ok(None) };
    if task.space_id != boards.dashboard || before.space_id != task.space_id {
        return Ok(None);
    }
    let (inbox, community) = (boards.inbox.clone(), boards.community.clone());
    let link = db
        .query_row(
            "SELECT x.idea_id,l.columns FROM roadmap_development x
         JOIN lists l ON l.id=? AND l.space_id=? AND l.deleted=0
         JOIN spaces s ON s.id=l.space_id AND s.name='Ondaero Development Dashboard'
         WHERE x.development_id=?",
            [&task.list_id, &task.space_id, &task.id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .await
        .optional()?;
    let Some((id, columns)) = link else { return Ok(None) };
    let done_column = crate::work::column_for(&columns_of_text(columns), "done");
    let released = |t: &Task| t.done || (done_column.is_some() && t.column_id == done_column);
    let done = released(task);
    if before.list_id == task.list_id && done == released(before) {
        return Ok(None);
    }
    let Some((old, false)) = task_held(db, &id).await? else {
        return Ok(None);
    };
    if old.space_id != community || old.list_id != inbox {
        return Ok(None);
    }
    let columns = db
        .query_row(
            "SELECT l.columns FROM roadmap_cards c JOIN roadmap_ideas i ON i.task_id=c.task_id
         JOIN lists l ON l.id=c.list_id AND l.space_id=c.space_id AND l.deleted=0
         JOIN spaces s ON s.id=l.space_id AND s.name='Ondaero Community Ideas'
         WHERE c.task_id=? AND c.list_id=? AND c.space_id=?",
            [&id, &inbox, &community],
            |r| r.get::<_, Option<String>>(0),
        )
        .await
        .optional()?;
    let Some(columns) = columns else { return Ok(None) };
    let stage = if done { "released" } else { "developing" };
    let mut idea = old.clone();
    if let Some(column) = columns_of_text(columns)
        .into_iter()
        .find(|c| idea_stage(&c.name) == stage)
    {
        idea.column_id = Some(column.id);
    }
    if idea.done != done {
        idea.done = done;
        idea.done_at_ms = done.then(now_ms);
    }
    if idea == old {
        return Ok(None);
    }
    idea.touched();
    save(db, &idea).await?;
    Ok(Some(Changed::of(Some(&old), idea, "")))
}

// Public dates track status changes, never edits to private notes, assignments or reminders.
async fn roadmap_change(db: &mut Db, actor: &Actor, before: &Task, task: &Task) -> Result<Option<Box<Changed>>> {
    let mut companion = None;
    if before.done != task.done || before.column_id != task.column_id || before.list_id != task.list_id {
        companion = sync_idea_completion(db, before, task).await?.map(Box::new);
        db.execute(
            "UPDATE roadmap_cards SET updated_ms=? WHERE task_id IN
            (SELECT idea_id FROM roadmap_development WHERE development_id=?)",
            params![now_ms(), task.id],
        )
        .await?;
    }
    if before.list_id != task.list_id || before.space_id != task.space_id {
        db.execute("DELETE FROM roadmap_cards WHERE task_id = ?", [&task.id])
            .await?;
    } else if before.done != task.done || before.column_id != task.column_id {
        db.execute(
            "UPDATE roadmap_cards SET updated_ms = ? WHERE task_id = ?",
            params![now_ms(), task.id],
        )
        .await?;
    }
    if companion.is_none() && (before.column_id != task.column_id || before.done != task.done) {
        companion = start_development(db, actor, task)
            .await?
            .map(|t| Box::new(Changed::of(None, t, &actor.user_id)));
    }
    Ok(companion)
}

/// Intake at a locked, operator-selected inbox. Visitors cannot choose any other task fields.
pub(crate) async fn receive_idea(db: &mut Db, space: &str, list: &str, heading: &str, details: &str) -> Result<Task> {
    let now = now_ms();
    let task = Task {
        id: crate::random::id(),
        title: title(&format!("Идея с сайта · {heading}"))?,
        note: note(details)?,
        created_ms: now,
        updated_ms: now,
        list_id: list.to_owned(),
        space_id: space.to_owned(),
        version: 1,
        ..Task::default()
    };
    save(db, &task).await?;
    Ok(task)
}

async fn save(db: &mut Db, task: &Task) -> Result<()> {
    db.execute(
        "INSERT INTO tasks (id, title, done, done_at_ms, created_ms, updated_ms, deleted, due_ms, list_id, space_id, \
         created_by, note, due_date, due_time, plan_day, remind_at_ms, remind_sent_ms, remind_devices, version, \
         remind_repeat, remind_by, pinned, tags, subtasks, assignees, attachments, column_id, rank) \
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET \
         title = excluded.title, done = excluded.done, done_at_ms = excluded.done_at_ms, \
         updated_ms = excluded.updated_ms, deleted = 0, due_ms = excluded.due_ms, list_id = excluded.list_id, \
         space_id = excluded.space_id, note = excluded.note, due_date = excluded.due_date, \
         due_time = excluded.due_time, plan_day = excluded.plan_day, remind_at_ms = excluded.remind_at_ms, \
         remind_sent_ms = excluded.remind_sent_ms, remind_devices = excluded.remind_devices, version = excluded.version, \
         remind_repeat = excluded.remind_repeat, remind_by = excluded.remind_by, pinned = excluded.pinned, \
         tags = excluded.tags, subtasks = excluded.subtasks, assignees = excluded.assignees, \
         attachments = excluded.attachments, column_id = excluded.column_id, rank = excluded.rank",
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
            task.rank,
        ],
    ).await?;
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
            "rank": self.rank,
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
            "rank": self.rank,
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

    /// `clock` is that of whoever changes it. The same date and time given again keep their moment: someone elsewhere
    /// who edits the title does not move it.
    fn set_due(&mut self, clock: &Clock, date: Option<String>, time: Option<String>) {
        if self.due_ms.is_some() && date.is_some() && (&self.due_date, &self.due_time) == (&date, &time) {
            return;
        }
        self.due_ms = date.as_deref().and_then(|date| clock.moment(date, time.as_deref()));
        self.due_date = date;
        self.due_time = time;
    }
}

/// A task the caller may see.
pub async fn get_task(db: &mut Db, actor: &Actor, id: &str) -> Result<Task> {
    match task_row(db, id).await? {
        Some((task, false)) => {
            list_role(db, &actor.eyes, &task.list_id)
                .await?
                .ok_or(Error::NotFound("task"))?;
            Ok(task)
        }
        _ => Err(Error::NotFound("task")),
    }
}

/// Returns the caller's own planned tasks. Legacy days belong here only for a workspace
/// with a single member and a personal default list; shared legacy days stay unmodified.
pub async fn personal_plan(db: &mut Db, actor: &Actor) -> Result<Vec<(String, String)>> {
    let q = format!(
        "WITH own AS (
            SELECT t.id, CASE WHEN p.task_id IS NOT NULL THEN p.day
                WHEN EXISTS (SELECT 1 FROM lists l WHERE l.space_id=t.space_id AND l.is_default=1)
                     AND NOT EXISTS (SELECT 1 FROM space_members o
                         WHERE o.space_id=t.space_id AND o.user_id<>?2)
                THEN t.plan_day ELSE NULL END AS day
            FROM tasks t JOIN {} m ON m.list_id=t.list_id AND m.user_id=?1
            LEFT JOIN member_task_plan p ON p.task_id=t.id AND p.person_id=?2
            WHERE t.deleted=0
         ) SELECT id, day FROM own WHERE day IS NOT NULL ORDER BY day,id",
        lists_view(&actor.eyes)
    );
    Ok(db
        .query_map(&q, [&actor.eyes, &actor.user_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .await?)
}

/// Planning is personal, even for a viewer of a shared task. A read-only token cannot write.
/// Keep a NULL row to explicitly override a legacy personal day without changing legacy clients.
pub async fn set_personal_plan(db: &mut Db, actor: &Actor, task_id: &str, day: Option<&str>) -> Result<()> {
    if !actor.write {
        return Err(Error::Scope);
    }
    get_task(db, actor, task_id).await?;
    let day = day
        .map(|day| valid_date(day).ok_or_else(|| invalid("day", "expected a date YYYY-MM-DD")))
        .transpose()?;
    db.execute(
        "INSERT INTO member_task_plan (person_id,task_id,day) VALUES (?,?,?)
         ON CONFLICT(person_id,task_id) DO UPDATE SET day=excluded.day",
        params![actor.user_id, task_id, day],
    )
    .await?;
    Ok(())
}

async fn task_to_change(tx: &mut Db, actor: &Actor, id: &str) -> Result<Task> {
    let lock = tx.for_update();
    let Some((task, false)) = task_in(tx, id, lock).await? else {
        return Err(Error::NotFound("task"));
    };
    list_role(tx, &actor.eyes, &task.list_id)
        .await?
        .ok_or(Error::NotFound("task"))?;
    write_board(tx, actor, &task.list_id).await?;
    Ok(task)
}

/// Every task (not deleted) in the spaces a person is in, as devices get them when they connect.
pub async fn tasks_of(db: &mut Db, user: &str) -> Result<Vec<Task>> {
    tasks_seen(db, user, "1 = 1", Vec::new()).await
}

/// Of the tasks `user` sees, those `filter` (on `t`, its arguments after the first) picks.
async fn tasks_seen(db: &mut Db, user: &str, filter: &str, more: Vec<crate::db::Val>) -> Result<Vec<Task>> {
    let query = format!(
        "SELECT t.*,m.space_id AS visible_space FROM tasks t JOIN {} m ON m.list_id=t.list_id \
         WHERE m.user_id = ? AND t.deleted = 0 AND {filter} ORDER BY t.created_ms, t.rowid",
        lists_view(user)
    );
    let mut args = params![user];
    args.extend(more);
    Ok(db
        .query_map(&query, args, |r| {
            let mut t = task_of(r)?;
            t.space_id = r.get("visible_space")?;
            Ok(t)
        })
        .await?)
}

/// Rows nobody asks for any more: the marks of tasks deleted long ago, requests remembered, invitations, codes and
/// tokens out of time. The hub does it now and then (`hub::tidy_often`).
pub async fn forget_old(db: &mut Db) -> Result<()> {
    let now = now_ms();
    for (query, before) in [
        (
            "DELETE FROM tasks WHERE deleted = 1 AND updated_ms < ?",
            now - TOMBSTONE_MS,
        ),
        ("DELETE FROM idempotency WHERE created_ms < ?", now - KEY_KEPT_MS),
        ("DELETE FROM person_invites WHERE expires_ms < ?", now),
        ("DELETE FROM space_invites WHERE expires_ms < ?", now),
        ("DELETE FROM signin_codes WHERE expires_ms < ?", now),
        ("DELETE FROM oauth_tokens WHERE expires_ms < ?", now),
    ] {
        db.execute(query, [before]).await?;
    }
    crate::agents::forget_old(db).await?;
    crate::api::forget_old_approvals(db).await?;
    forget_mailed_invites(db).await
}

// Finding tasks

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub column_id: Option<String>,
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
    /// Only these tasks (`true`), or all but these (`false`).
    pub among: Option<(bool, std::collections::HashSet<String>)>,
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

pub async fn list_tasks(db: &mut Db, actor: &Actor, clock: &Clock, query: &Query) -> Result<Page> {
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
    let mut first_column = false;
    if query.column_id.is_some() && query.list_id.is_none() {
        return Err(invalid("column_id", "also give list_id"));
    }
    if let Some(list) = &query.list_id {
        let found = list_row(db, list).await?.ok_or(Error::NotFound("list"))?;
        list_role(db, &actor.eyes, &found.id)
            .await?
            .ok_or(Error::NotFound("list"))?;
        if let Some(column) = &query.column_id {
            first_column = found.columns.first().is_some_and(|c| c.id == *column);
            if !found.columns.iter().any(|c| c.id == *column) {
                return Err(invalid("column_id", "unknown board column"));
            }
        }
    }
    if let Some(space) = &query.space_id
        && !spaces(db, &actor.eyes).await?.iter().any(|(id, _, _)| id == space)
    {
        return Err(Error::NotFound("space"));
    }
    let text = query
        .text
        .as_deref()
        .map(str::to_lowercase)
        .filter(|text| !text.is_empty());
    // What the database can pick it picks; letter case and days in the hub's time zone are for the code below.
    let (mut filter, mut args) = ("1 = 1".to_string(), Vec::new());
    for (column, value) in [("t.list_id", &query.list_id), ("t.plan_day", &my_day)] {
        if let Some(value) = value {
            filter += &format!(" AND {column} = ?");
            args.extend(params![value]);
        }
    }
    if let Some(column) = &query.column_id {
        filter += if first_column {
            " AND (t.column_id = ? OR t.column_id IS NULL)"
        } else {
            " AND t.column_id = ?"
        };
        args.extend(params![column]);
    }
    if status != "all" {
        filter += " AND t.done = ?";
        args.extend(params![i64::from(status == "done")]);
    }
    let mut found: Vec<(String, Task)> = tasks_seen(db, &actor.eyes, &filter, args)
        .await?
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
        .filter(|task| {
            query
                .among
                .as_ref()
                .is_none_or(|(wanted, ids)| ids.contains(&task.id) == *wanted)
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
pub async fn create_task(
    db: &mut Db,
    actor: &Actor,
    clock: &Clock,
    new: &NewTask,
    key: Option<&str>,
) -> Result<Created> {
    let fingerprint = new.fingerprint();
    let (key, kept_for) = match key {
        Some(key) if key.is_empty() || key.len() > 200 => {
            return Err(invalid("idempotency_key", "from 1 to 200 characters"));
        }
        Some(key) => (format!("key:{key}"), KEY_KEPT_MS),
        None => (format!("same:{fingerprint}"), SAME_CREATE_MS),
    };
    let now = now_ms();
    let mut tx = db.begin().await?;
    // The same request twice at once: the second waits, and then finds what the first made.
    tx.exclusive(&format!("request:{}:{key}", actor.principal)).await?;
    let earlier: Option<(String, String)> = tx
        .query_row(
            "SELECT fingerprint, task_id FROM idempotency WHERE principal = ? AND key = ? AND created_ms >= ?",
            params![actor.principal, key, now - kept_for],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await
        .optional()?;
    if let Some((earlier_fingerprint, task_id)) = earlier {
        if earlier_fingerprint != fingerprint {
            return Err(Error::KeyReused);
        }
        match get_task(&mut tx, actor, &task_id).await {
            Ok(task) => {
                write_board(&mut tx, actor, &task.list_id).await?;
                return Ok(Created { task, replayed: true });
            }
            Err(Error::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }

    let title = title(&new.title)?;
    let note = note(new.note.as_deref().unwrap_or_default())?;
    let wanted = match &new.list_id {
        Some(id) => id.clone(),
        None => {
            if !actor.write {
                return Err(Error::Scope);
            }
            let list = default_list(&mut tx, &actor.user_id).await?.id;
            if crate::agents::is_integration(&actor.eyes) && list_role(&mut tx, &actor.eyes, &list).await?.is_none() {
                return Err(invalid(
                    "list_id",
                    "say which list: the person's default one is not open to this integration",
                ));
            }
            list
        }
    };
    let list = list_to_fill(&mut tx, &wanted).await?.ok_or(Error::NotFound("list"))?;
    write_board(&mut tx, actor, &list.id).await?;
    let column_id = match new.column_id.as_deref() {
        Some(id) => Some(column_field(&mut tx, &list.id, id).await?),
        None => None,
    };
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
            Some(value) => assignees_field(&mut tx, &list.id, value).await?,
            None => Vec::new(),
        },
        column_id,
        version: 1,
        ..Task::default()
    };
    step_owners(&mut tx, &mut task, &[], true).await?;
    task.set_due(clock, due_date, due_time);
    save(&mut tx, &task).await?;
    remember(&mut tx, actor, &key, &fingerprint, &task.id, now).await?;
    tx.commit().await?;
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
async fn column_field(db: &mut Db, list_id: &str, id: &str) -> Result<String> {
    match list_row(db, list_id).await? {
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
    pub(crate) companion: Option<Box<Changed>>,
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
            companion: None,
            left_list: before.filter(|b| b.list_id != task.list_id).map(|b| b.list_id.clone()),
            task,
            same: false,
            left_space,
            assigned,
            by: by.into(),
        }
    }
}

async fn finish(db: &mut Db, actor: &Actor, before: &Task, mut task: Task) -> Result<Changed> {
    if task == *before {
        let mut changed = Changed::of(Some(before), task, &actor.user_id);
        changed.same = true;
        changed.assigned.clear();
        return Ok(changed);
    }
    task.assignees = keep_assignees(db, &task.list_id, &task.assignees).await?;
    task.touched();
    save(db, &task).await?;
    let mut changed = Changed::of(Some(before), task, &actor.user_id);
    changed.companion = roadmap_change(db, actor, before, &changed.task).await?;
    Ok(changed)
}

/// Of `people`, those who may change tasks in `list` (each once, at most `ASSIGNEES_MAX`).
async fn keep_assignees(db: &mut Db, list: &str, people: &[String]) -> Result<Vec<String>> {
    let mut kept: Vec<String> = Vec::new();
    if people.is_empty() {
        return Ok(kept);
    }
    let query = "SELECT user_id FROM list_access WHERE list_id = ? AND role <> 'viewer'";
    let able: std::collections::HashSet<String> = db
        .query_map(query, [list], |row| row.get(0))
        .await?
        .into_iter()
        .collect();
    for person in people {
        if kept.len() < ASSIGNEES_MAX && !kept.contains(person) && able.contains(person) {
            kept.push(person.clone());
        }
    }
    Ok(kept)
}

/// Tags as kept: trimmed, at most `TAG_MAX` characters, none empty or twice (letter case aside), at most
/// `TAGS_MAX`. Null: none. Not a list: `None`.
/// Each tag on the tasks `eyes` see, with how many open and done tasks have it, letter case aside.
pub async fn tags_seen(db: &mut Db, eyes: &str, space: Option<&str>) -> Result<Vec<Value>> {
    let query = format!(
        "SELECT t.tags, t.done, a.space_id FROM tasks t JOIN {} a ON a.list_id = t.list_id AND a.user_id = ? \
         WHERE t.deleted = 0 AND t.tags IS NOT NULL AND t.tags <> '[]'",
        crate::agents::lists_view(eyes)
    );
    let rows = db
        .query_map(&query, [eyes], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? != 0,
                row.get::<_, String>(2)?,
            ))
        })
        .await?;
    let rows = rows
        .into_iter()
        .filter(|(_, _, home)| space.is_none_or(|space| space == home));
    let mut counts: indexmap::IndexMap<String, (String, i64, i64)> = indexmap::IndexMap::new();
    for (tags, done, _) in rows {
        for tag in serde_json::from_str::<Vec<String>>(&tags).unwrap_or_default() {
            let entry = counts.entry(tag.to_lowercase()).or_insert((tag, 0, 0));
            if done { entry.2 += 1 } else { entry.1 += 1 }
        }
    }
    let mut out: Vec<_> = counts.into_values().collect();
    out.sort_by(|a, b| (b.1 + b.2).cmp(&(a.1 + a.2)).then_with(|| a.0.cmp(&b.0)));
    Ok(out
        .into_iter()
        .map(|(name, open, done)| json!({"name": name, "open": open, "done": done}))
        .collect())
}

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
        let mut step = json!({"id": id, "title": title, "done": py::truthy_of(item, "done"), "position": position});
        if let Some(ids) = item.get("assignee_ids") {
            step["assignee_ids"] = ids.clone();
        }
        kept.push(step);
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
async fn assignees_field(db: &mut Db, list: &str, value: &Value) -> Result<Vec<String>> {
    let people = person_ids(value).ok_or_else(|| invalid("assignee_ids", "a list of person ids, or null"))?;
    let kept = keep_assignees(db, list, &people).await?;
    match people.iter().find(|person| !kept.contains(person)) {
        Some(person) if kept.len() < ASSIGNEES_MAX => Err(invalid(
            "assignee_ids",
            format!("{person} is not a person who may change tasks in this list"),
        )),
        Some(_) => Err(invalid("assignee_ids", format!("at most {ASSIGNEES_MAX}"))),
        None => Ok(kept),
    }
}

fn remove_step_owner(task: &mut Task, person: &str) -> bool {
    let mut changed = false;
    for step in &mut task.subtasks {
        if let Some(ids) = step.get_mut("assignee_ids").and_then(Value::as_array_mut) {
            let len = ids.len();
            ids.retain(|id| id != person);
            changed |= ids.len() != len;
        }
    }
    changed
}

/// Old clients omit owners when sending the complete checklist. Preserve them
/// by step id. Explicit assignments require board write access for every owner.
async fn step_owners(db: &mut Db, task: &mut Task, previous: &[Value], strict: bool) -> Result<()> {
    let mut allowed = None;
    for step in &mut task.subtasks {
        let explicit = step.get("assignee_ids");
        let ids = explicit.or_else(|| {
            previous
                .iter()
                .find(|old| old["id"] == step["id"])
                .and_then(|old| old.get("assignee_ids"))
        });
        let Some(ids) = ids else { continue };
        let people = person_ids(ids).unwrap_or_default();
        if allowed.is_none() {
            let query = "SELECT user_id FROM list_access WHERE list_id=? AND role <> 'viewer'";
            allowed = Some(db.query_map(query, [&task.list_id], |r| r.get::<_, String>(0)).await?);
        }
        let mut kept = Vec::new();
        for id in &people {
            if kept.len() < ASSIGNEES_MAX && allowed.as_ref().unwrap().contains(id) && !kept.contains(id) {
                kept.push(id.clone());
            }
        }
        if strict && explicit.is_some() && !ids.is_null() && ids.as_array().map(Vec::len) != Some(kept.len()) {
            return Err(invalid(
                "assignee_ids",
                "give distinct ids of people who can edit the board",
            ));
        }
        step["assignee_ids"] = json!(kept);
    }
    Ok(())
}

/// Person ids as given (strings only). Null: none. Not a list: `None`.
pub fn person_ids(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::Array(items) => Some(items.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        _ => None,
    }
}

pub async fn update_task(
    db: &mut Db,
    actor: &Actor,
    clock: &Clock,
    id: &str,
    patch: &Patch,
    expected_version: Option<i64>,
) -> Result<Changed> {
    let mut tx = db.begin().await?;
    let db = &mut *tx;
    let before = task_to_change(db, actor, id).await?;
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
        let list = list_to_fill(db, list_id).await?.ok_or(Error::NotFound("list"))?;
        write_board(db, actor, &list.id).await?;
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
    if patch.subtasks.is_some() || task.list_id != before.list_id {
        step_owners(db, &mut task, &before.subtasks, patch.subtasks.is_some()).await?;
    }
    if let Some(assignees) = &patch.assignees {
        task.assignees = assignees_field(db, &task.list_id, assignees).await?;
    }
    match &patch.column_id {
        Change::Keep => {}
        Change::Clear => task.column_id = None,
        Change::Set(id) => task.column_id = Some(column_field(db, &task.list_id, id).await?),
    }
    let changed = finish(db, actor, &before, task).await?;
    tx.commit().await?;
    Ok(changed)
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
pub async fn set_done(db: &mut Db, actor: &Actor, id: &str, done: bool) -> Result<Changed> {
    let mut tx = db.begin().await?;
    let before = task_to_change(&mut tx, actor, id).await?;
    let mut task = before.clone();
    if task.done != done {
        task.done = done;
        task.done_at_ms = done.then(now_ms);
    }
    let changed = finish(&mut tx, actor, &before, task).await?;
    tx.commit().await?;
    Ok(changed)
}

/// Plans it for a day ("My day" on that date), or for none.
pub async fn set_my_day(db: &mut Db, actor: &Actor, clock: &Clock, id: &str, day: Option<&str>) -> Result<Changed> {
    let mut tx = db.begin().await?;
    let before = task_to_change(&mut tx, actor, id).await?;
    let mut task = before.clone();
    task.plan_day = date_field(clock, "date", day)?;
    let changed = finish(&mut tx, actor, &before, task).await?;
    tx.commit().await?;
    Ok(changed)
}

/// Sets its reminder to a moment, or takes it away (and its repeat with it). `repeat` left as it is keeps the one it has.
pub async fn set_reminder(
    db: &mut Db,
    actor: &Actor,
    clock: &Clock,
    id: &str,
    at: Option<&str>,
    repeat: &Change<String>,
) -> Result<Changed> {
    let mut tx = db.begin().await?;
    let before = task_to_change(&mut tx, actor, id).await?;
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
    let changed = finish(&mut tx, actor, &before, task).await?;
    tx.commit().await?;
    Ok(changed)
}

/// The reminder due at `at` went out, at `now`, to `devices` devices. A repeating one moves on to its next time
/// after `now` (the due date stays as it is): the task as it is then, for the devices to be told.
pub async fn reminded(
    db: &mut Db,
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
        )
        .await?;
        return Ok(None);
    };
    let mut task = task.clone();
    task.remind_at_ms = Some(next);
    task.remind_sent_ms = Some(now);
    task.remind_devices = Some(devices as i64);
    task.touched();
    save(db, &task).await?;
    Ok(Some(task))
}

/// Whom a task's reminder rings for: its assignees; with none, whoever set the reminder (for a reminder at the due
/// time: whoever made the task); if they have left the space, all its people.
pub async fn reminded_people(db: &mut Db, task: &Task) -> Result<Vec<String>> {
    let members = members(db, &format!("board:{}", task.list_id)).await?;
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

/// When an open task is reminded of, in SQL as in `Task::remind_at`: its reminder, else its due time (a due moment from
/// before due dates, with no `due_date` kept, reminds as it did). The index `tasks_remind` is on exactly this.
const REMIND_AT: &str = "COALESCE(remind_at_ms, \
     CASE WHEN due_time IS NOT NULL OR due_date IS NULL THEN due_ms END)";

/// When the next reminder after `after` is.
pub async fn next_reminder(db: &mut Db, after: i64) -> crate::db::Result<Option<i64>> {
    let query = format!("SELECT MIN({REMIND_AT}) FROM tasks WHERE deleted = 0 AND done = 0 AND {REMIND_AT} > ?");
    db.query_row(&query, [after], |row| row.get(0)).await
}

/// The most reminders sent in one go: after a long pause there may be many.
const REMINDERS_AT_ONCE: i64 = 200;

/// The open tasks to be reminded of after `last` and by `now`, the soonest first, and up to when these are all of them.
pub async fn reminders_between(db: &mut Db, last: i64, now: i64) -> crate::db::Result<(i64, Vec<(i64, Task)>)> {
    let at = |row: &Row| row.get::<_, i64>("at");
    let due = format!("deleted = 0 AND done = 0 AND {REMIND_AT} > ?1 AND {REMIND_AT} <= ?2");
    // Never only some of those of one moment: the rest would be taken for sent.
    let query = format!(
        "SELECT {REMIND_AT} AS at FROM tasks WHERE {due} ORDER BY {REMIND_AT} LIMIT 1 OFFSET {REMINDERS_AT_ONCE}"
    );
    let upto = db.query_row(&query, [last, now], at).await.optional()?.unwrap_or(now);
    let query = format!(
        "SELECT *, {REMIND_AT} AS at FROM tasks WHERE {due} ORDER BY {REMIND_AT}, id{}",
        db.for_update()
    );
    let found = db
        .query_map(&query, [last, upto], |row| Ok((at(row)?, task_of(row)?)))
        .await?;
    Ok((upto.max(last), found))
}

// The devices' sync (protocol 2's `task` put and delete)

/// A put from a device of `user`: kept if it is newer than what is kept and the person may change it there.
/// Fields it does not carry stay as they are (a device from before lists keeps a task's list, note and day).
pub async fn device_put(db: &mut Db, user: &str, clock: &Clock, put: &Object) -> Result<Option<Changed>> {
    let id = py::cut(&py::text_of(put, "id", ""), 64);
    let title = py::clean(&py::text_of(put, "title", ""), TITLE_MAX);
    if id.is_empty() || title.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    let updated = py::int_or(put, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
    let actor = Actor::person(user, true, String::new());
    let mut tx = db.begin().await?;
    let db = &mut *tx;
    let held = task_held(db, &id).await?;
    // Asked once the task is held: its list may have been deleted while this waited for it.
    let retired = "SELECT EXISTS(SELECT 1 FROM retired_objects WHERE kind='task' AND id=?)";
    if db.query_row(retired, [&id], |r| r.get::<_, bool>(0)).await? {
        return Ok(None);
    }
    let before = match held {
        Some((task, _)) => {
            // Someone else's task (or one this person only views): not theirs to change, and not told why.
            if list_role(db, user, &task.list_id)
                .await?
                .is_none_or(|role| !role.writes())
            {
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
            let list = default_list(db, user).await?;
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
            let Some(list) = list_to_fill(db, list_id).await? else {
                return Ok(None);
            };
            match write_board(db, &actor, &list.id).await {
                Ok(()) => {}
                Err(Error::Db(error)) => return Err(Error::Db(error)),
                Err(_) => return Ok(None),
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
        task.column_id = match (wanted, list_row(db, &task.list_id).await?) {
            (Some(id), Some(list)) if list.has_column(id) => Some(id.to_string()),
            _ => None,
        };
    }
    if let Some(rank) = put.get("rank") {
        match rank.as_str() {
            Some(text) if valid_rank(text) => task.rank = Some(text.into()),
            None if rank.is_null() => task.rank = None,
            _ => {}
        }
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
    task.assignees = keep_assignees(db, &task.list_id, &task.assignees).await?;
    step_owners(
        db,
        &mut task,
        before.as_ref().map_or(&[], |t| t.subtasks.as_slice()),
        false,
    )
    .await?;
    task.version += 1;
    task.updated_ms = updated;
    save(db, &task).await?;
    let mut changed = Changed::of(before.as_ref(), task, user);
    if let Some(previous) = &before {
        changed.companion = roadmap_change(db, &actor, previous, &changed.task).await?;
    }
    tx.commit().await?;
    Ok(Some(changed))
}

/// Deletes a task for everyone who sees it: the space it was in, and when.
pub async fn delete_task(db: &mut Db, actor: &Actor, id: &str) -> Result<(String, i64)> {
    let mut tx = db.begin().await?;
    let task = task_to_change(&mut tx, actor, id).await?;
    // Newer than any copy a device may still send.
    let updated = now_ms().max(task.updated_ms + 1);
    tx.execute(
        "UPDATE tasks SET deleted = 1, updated_ms = ?, version = version + 1 WHERE id = ?",
        params![updated, id],
    )
    .await?;
    tx.execute("DELETE FROM roadmap_cards WHERE task_id = ?", [id]).await?;
    tx.commit().await?;
    Ok((task.space_id, updated))
}

/// A delete from a device of `user`: the space the task was in, if it was deleted.
pub async fn device_delete(db: &mut Db, user: &str, id: &str, updated: i64) -> Result<Option<String>> {
    let updated = updated.min(now_ms() + CLOCK_AHEAD_MS);
    let mut tx = db.begin().await?;
    let lock = tx.for_update();
    let Some((task, _)) = task_in(&mut tx, id, lock).await? else {
        return Ok(None);
    };
    let role = list_role(&mut tx, user, &task.list_id).await?;
    if role.is_none_or(|role| !role.writes()) || task.updated_ms >= updated {
        return Ok(None);
    }
    tx.execute(
        "UPDATE tasks SET deleted = 1, updated_ms = ?, version = version + 1 WHERE id = ?",
        params![updated, id],
    )
    .await?;
    tx.execute("DELETE FROM roadmap_cards WHERE task_id = ?", [id]).await?;
    tx.commit().await?;
    Ok(Some(task.space_id))
}

/// A list made or renamed on a device of `user` (the device makes its id): kept if it is newer than what is kept
/// and the person may change lists there. A new one goes to the space of their default list if
/// `space_id` is missing or null, to `space_id` if it is theirs to change, and is dropped otherwise. With a
/// `columns` array its columns become those (`clean_columns`), and the tasks of a column that is gone move to the
/// first one left; without one (or with something else) they stay as they are.
pub async fn device_list_put(db: &mut Db, user: &str, put: &Object) -> Result<Option<ListChanged>> {
    let id = py::cut(&py::text_of(put, "id", ""), 64);
    let name = py::clean(&py::text_of(put, "name", ""), LIST_NAME_MAX);
    if id.is_empty() || name.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    let updated = py::int_or(put, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
    let position = py::int(put.get("position"));
    let columns = put.get("columns").and_then(clean_columns);
    let mut tx = db.begin().await?;
    let db = &mut *tx;
    db.exclusive(&format!("list:{id}")).await?;
    let query = format!("SELECT *, deleted AS gone FROM lists WHERE id = ?{}", db.for_update());
    let kept = db
        .query_row(&query, [&id], |row| {
            Ok((list_of(row)?, row.get::<_, i64>("gone")? != 0))
        })
        .await
        .optional()?;
    let retired = "SELECT EXISTS(SELECT 1 FROM retired_objects WHERE kind='list' AND id=?)";
    if db.query_row(retired, [&id], |r| r.get::<_, bool>(0)).await? {
        return Ok(None);
    }
    if let Some((mut list, gone)) = kept {
        // Someone else's list, one only viewed, a deleted one, or an older change: dropped, and not told why.
        if gone
            || !list_role(db, user, &list.id).await?.is_some_and(Role::writes)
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
        let moved = match columns {
            Some(columns) => set_columns(db, &mut list, columns).await?,
            None => Vec::new(),
        };
        db.execute(
            "UPDATE lists SET name = ?, position = ?, updated_ms = ? WHERE id = ?",
            params![list.name, list.position, list.updated_ms, list.id],
        )
        .await?;
        write_columns(db, &list).await?;
        tx.commit().await?;
        return Ok(Some(ListChanged { list, moved }));
    }
    let space = match put.get("space_id") {
        // Missing or null (what phones send for a list made on them): the person's default space.
        None | Some(Value::Null) => default_list(db, user).await?.space_id,
        Some(Value::String(space)) if role(db, user, space).await?.is_some_and(Role::writes) => space.clone(),
        Some(_) => return Ok(None),
    };
    let position = match position {
        Some(position) => position,
        None => {
            db.query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM lists WHERE space_id = ?",
                [&space],
                |row| row.get(0),
            )
            .await?
        }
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
    )
    .await?;
    tx.commit().await?;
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
pub async fn delete_list(db: &mut Db, actor: &Actor, id: &str, updated: i64) -> Result<Option<DeletedList>> {
    let updated = updated.min(now_ms() + CLOCK_AHEAD_MS);
    let mut tx = db.begin().await?;
    let query = format!(
        "SELECT space_id, is_default, updated_ms FROM lists WHERE id = ? AND deleted = 0{}",
        tx.for_update()
    );
    let kept: Option<(String, bool, i64)> = tx
        .query_row(&query, [id], |row| {
            Ok((row.get(0)?, row.get::<_, i64>(1)? != 0, row.get(2)?))
        })
        .await
        .optional()?;
    let Some((space, is_default, list_updated)) = kept else {
        return Ok(None);
    };
    let Some(role) = role(&mut tx, &actor.eyes, &space).await? else {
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
    let gone = erase_list(&mut tx, id, space, updated).await?;
    tx.commit().await?;
    Ok(Some(gone))
}

async fn erase_list(tx: &mut Db, id: &str, space: String, updated: i64) -> Result<DeletedList> {
    let board_guests = guests(tx, id).await?;
    let query = format!(
        "SELECT id, updated_ms, deleted FROM tasks WHERE list_id = ? ORDER BY id{}",
        tx.for_update()
    );
    let all: Vec<(String, i64, i64)> = tx
        .query_map(&query, [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .await?;
    // A tombstone newer than any copy a device may still send, as for a task deleted on its own.
    let tasks = all
        .into_iter()
        .filter(|(_, _, deleted)| *deleted == 0)
        .map(|(task, at, _)| (task, updated.max(at + 1)))
        .collect();
    let attachments = {
        let query = "SELECT id FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE list_id = ?)";
        tx.query_map(query, [id], |row| row.get(0)).await?
    };
    for sql in [
        "INSERT INTO pending_file_removal SELECT id FROM attachments \
         WHERE task_id IN (SELECT id FROM tasks WHERE list_id = ?) ON CONFLICT DO NOTHING",
        "DELETE FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE list_id = ?)",
        // Offline clients can replay puts. Keep only identifiers, never the deleted content.
        "INSERT INTO retired_objects SELECT 'task', id FROM tasks WHERE list_id = ? ON CONFLICT DO NOTHING",
        "INSERT INTO retired_objects VALUES ('list', ?) ON CONFLICT DO NOTHING",
        "DELETE FROM comments WHERE task_id IN (SELECT id FROM tasks WHERE list_id = ?)",
        "DELETE FROM tasks WHERE list_id = ?",
        "DELETE FROM member_view_sort WHERE view = ?",
        "DELETE FROM lists WHERE id = ?",
    ] {
        tx.execute(sql, [id]).await?;
    }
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
pub async fn attachment_room(db: &mut Db, user: &str, task_id: &str) -> Result<u64> {
    attachment_room_in(db, user, task_id, ATTACHMENTS_TOTAL).await
}

/// As `attachment_room`, with the hub's pool `hub_total` (a cloud hub counts each account's storage instead).
pub async fn attachment_room_in(db: &mut Db, user: &str, task_id: &str, hub_total: u64) -> Result<u64> {
    let task = get_task(db, &device_actor(user), task_id).await?;
    if !list_role(db, user, &task.list_id).await?.is_some_and(Role::writes) {
        return Err(Error::Forbidden("you only view this task's space".into()));
    }
    let query = "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT), \
         CAST(COALESCE(SUM(CASE WHEN task_id = ? THEN size END), 0) AS BIGINT) FROM attachments";
    let (on_hub, on_task) = if hub_total == u64::MAX {
        // Accounts have their own room: the whole table need not be added up.
        let query = "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM attachments WHERE task_id = ?";
        (0, db.query_row(query, [task_id], |row| row.get::<_, i64>(0)).await?)
    } else {
        db.query_row(query, [task_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .await?
    };
    Ok(ATTACHMENT_MAX
        .min(TASK_ATTACHMENTS_MAX.saturating_sub(on_task.max(0) as u64))
        .min(hub_total.saturating_sub(on_hub.max(0) as u64)))
}

/// A file just received, to be put on a task.
pub struct NewAttachment<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub size: u64,
    pub mime: &'a str,
    pub sha256: &'a str,
}

/// A file put on a task (its bytes already kept under its id): the task as it is now; `Err`: how much there is still
/// room for, less than it needs. The task is held meanwhile, so files put on it at once never add up to more.
pub async fn add_attachment(
    db: &mut Db,
    user: &str,
    task_id: &str,
    file: &NewAttachment<'_>,
    hub_total: u64,
) -> Result<std::result::Result<Changed, u64>> {
    let actor = device_actor(user);
    let mut tx = db.begin().await?;
    let before = task_to_change(&mut tx, &actor, task_id).await?;
    let left = attachment_room_in(&mut tx, user, task_id, hub_total).await?;
    if file.size > left {
        return Ok(Err(left));
    }
    let now = now_ms();
    tx.execute(
        "INSERT INTO attachments (id, task_id, name, size, mime, created_ms, created_by, sha256) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            file.id,
            task_id,
            file.name,
            file.size as i64,
            file.mime,
            now,
            user,
            file.sha256
        ],
    )
    .await?;
    let mut task = before.clone();
    task.attachments.push(
        json!({"id": file.id, "name": file.name, "size": file.size, "mime": file.mime, "created_ms": now, "by": user}),
    );
    let changed = finish(&mut tx, &actor, &before, task).await?;
    tx.commit().await?;
    Ok(Ok(changed))
}

/// An attachment `user` may read: its task's id, name and type.
pub async fn attachment_of(db: &mut Db, user: &str, id: &str) -> Result<(String, String, String)> {
    let found: Option<(String, String, String)> = db
        .query_row(
            "SELECT task_id, name, mime FROM attachments WHERE id = ?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .await
        .optional()?;
    let (task_id, name, mime) = found.ok_or(Error::NotFound("attachment"))?;
    get_task(db, &device_actor(user), &task_id)
        .await
        .map_err(|_| Error::NotFound("attachment"))?;
    Ok((task_id, name, mime))
}

/// Takes an attachment off its task (by someone who may change the task): the task as it is now.
pub async fn remove_attachment(db: &mut Db, user: &str, id: &str) -> Result<Changed> {
    let mut tx = db.begin().await?;
    let (task_id, _, _) = attachment_of(&mut tx, user, id).await?;
    let actor = device_actor(user);
    let before = task_to_change(&mut tx, &actor, &task_id).await?;
    tx.execute("DELETE FROM attachments WHERE id = ?", [id]).await?;
    let mut task = before.clone();
    task.attachments.retain(|attachment| attachment["id"] != id);
    let changed = finish(&mut tx, &actor, &before, task).await?;
    tx.commit().await?;
    Ok(changed)
}

/// A device acts for its person, reading and writing.
pub(crate) fn device_actor(user: &str) -> Actor {
    Actor::person(user, true, "")
}

// Comments on a task: anyone who may change it writes them; everyone who sees it reads them

pub const COMMENT_MAX: usize = 10_000;

async fn comment_wire(db: &mut Db, id: &str) -> Result<Option<Value>> {
    let query = format!("{COMMENT} WHERE c.id = ? AND c.deleted = 0");
    Ok(db.query_row(&query, [id], comment_of).await.optional()?)
}

const COMMENT: &str = "SELECT c.id, c.task_id, c.text, c.created_by, COALESCE(u.name, CASE c.created_by \
     WHEN 'deleted' THEN 'Deleted account' ELSE '' END), c.created_ms, c.updated_ms \
     FROM comments c LEFT JOIN users u ON u.id = c.created_by";

fn comment_of(row: &Row) -> crate::db::Result<Value> {
    Ok(
        json!({"id": row.get::<_, String>(0)?, "task_id": row.get::<_, String>(1)?,
              "text": row.get::<_, String>(2)?, "by": row.get::<_, String>(3)?,
              "by_name": row.get::<_, String>(4)?, "created_ms": row.get::<_, i64>(5)?,
              "updated_ms": row.get::<_, i64>(6)?}),
    )
}

/// A comment made or edited on a device of `user` (the device makes its id): the comment as kept and its task's
/// space, or `None` if it is not theirs to write (a task they only view, someone else's comment, an older edit).
pub async fn comment_put(db: &mut Db, user: &str, put: &Object) -> Result<Option<(Value, String)>> {
    let id = py::cut(&py::text_of(put, "id", ""), 64);
    let text = py::clean(&py::text_of(put, "text", ""), COMMENT_MAX);
    if id.is_empty() || text.is_empty() {
        return Ok(None);
    }
    let now = now_ms();
    let updated = py::int_or(put, "updated_ms", now).min(now + CLOCK_AHEAD_MS);
    let mut tx = db.begin().await?;
    tx.exclusive(&format!("comment:{id}")).await?;
    let kept: Option<(String, String, i64, i64)> = tx
        .query_row(
            "SELECT task_id, created_by, updated_ms, deleted FROM comments WHERE id = ?",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .await
        .optional()?;
    let task_id = match &kept {
        Some((task_id, _, _, _)) => task_id.clone(),
        None => py::text_of(put, "task_id", ""),
    };
    let task = match task_to_change(&mut tx, &device_actor(user), &task_id).await {
        Ok(task) => task,
        Err(Error::Db(error)) => return Err(Error::Db(error)),
        Err(_) => return Ok(None),
    };
    match kept {
        Some((_, by, at, deleted)) => {
            if by != user || deleted != 0 || at >= updated {
                return Ok(None);
            }
            tx.execute(
                "UPDATE comments SET text = ?, updated_ms = ? WHERE id = ?",
                params![text, updated, id],
            )
            .await?;
        }
        None => {
            let created = py::int_or(put, "created_ms", updated).min(updated);
            tx.execute(
                "INSERT INTO comments (id, task_id, created_by, text, created_ms, updated_ms) VALUES (?, ?, ?, ?, ?, ?)",
                params![id, task_id, user, text, created, updated],
            )
            .await?;
        }
    }
    let kept = comment_wire(&mut tx, &id).await?;
    tx.commit().await?;
    Ok(kept.map(|comment| (comment, task.space_id)))
}

/// Deletes a comment of `user`'s own: its task and the task's space.
pub async fn comment_delete(db: &mut Db, user: &str, id: &str) -> Result<Option<(String, String)>> {
    let mut tx = db.begin().await?;
    tx.exclusive(&format!("comment:{id}")).await?;
    let kept: Option<String> = tx
        .query_row(
            "SELECT task_id FROM comments WHERE id = ? AND created_by = ? AND deleted = 0",
            [id, user],
            |row| row.get(0),
        )
        .await
        .optional()?;
    let Some(task_id) = kept else { return Ok(None) };
    let task = match task_to_change(&mut tx, &device_actor(user), &task_id).await {
        Ok(task) => task,
        Err(Error::Db(error)) => return Err(Error::Db(error)),
        Err(_) => return Ok(None),
    };
    tx.execute(
        "UPDATE comments SET deleted = 1, updated_ms = ? WHERE id = ?",
        params![now_ms(), id],
    )
    .await?;
    tx.commit().await?;
    Ok(Some((task_id, task.space_id)))
}

/// The comments on a task `user` sees, the oldest first (`None`: no such task for them).
pub async fn comments_of(db: &mut Db, user: &str, task_id: &str) -> Result<Option<Vec<Value>>> {
    match get_task(db, &device_actor(user), task_id).await {
        Ok(_) => {}
        Err(Error::Db(error)) => return Err(Error::Db(error)),
        Err(_) => return Ok(None),
    }
    let query = format!("{COMMENT} WHERE c.task_id = ? AND c.deleted = 0 ORDER BY c.created_ms, c.rowid LIMIT 1000");
    Ok(Some(db.query_map(&query, [task_id], comment_of).await?))
}

// API tokens

/// A token an API client or MCP client uses; it is shown this once and kept only as its SHA-256.
pub async fn add_token(
    db: &mut Db,
    user: &str,
    name: &str,
    write: bool,
    expires_ms: Option<i64>,
    grants: &crate::agents::Grants,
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
    ).await?;
    let most = match (write, grants.all_spaces) {
        (false, _) => "read",
        (true, false) => "write",
        (true, true) => "full",
    };
    let new = crate::agents::NewIntegration {
        id: &id,
        person: user,
        kind: "token",
        client_id: None,
        name: &name,
        access: most,
    };
    crate::agents::add(db, &new, grants).await?;
    let shown = json!({"id": id, "user_id": user, "name": name, "scopes": scopes.split(' ').collect::<Vec<_>>(),
                       "created_at": utc(now), "expires_at": expires_ms.map(utc)});
    Ok((shown, token))
}

/// A token's id, person, scopes, expiry, revocation and last use.
type TokenRow = (String, String, String, Option<i64>, Option<i64>, Option<i64>);

/// The token's person, its id and whether it writes; `None` if unknown, revoked or expired.
pub async fn token_user(db: &mut Db, token: &str) -> Result<Option<(String, String, bool)>> {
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
        .await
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
        db.execute("UPDATE api_tokens SET last_used_ms = ? WHERE id = ?", params![now, id])
            .await?;
    }
    let write = scopes.split(' ').any(|scope| scope == WRITE);
    Ok(Some((id, user, write)))
}

pub async fn tokens(db: &mut Db, user: Option<&str>) -> Result<Vec<Value>> {
    let query = "SELECT t.id, t.user_id, t.name, t.scopes, t.created_ms, t.last_used_ms, t.expires_ms, t.revoked_ms, d.name \
         FROM api_tokens t LEFT JOIN devices d ON d.id = t.device_id \
         WHERE ?1 IS NULL OR t.user_id = ?1 ORDER BY t.created_ms";
    let rows = db
        .query_map(query, [user], |row| {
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
        })
        .await?;
    Ok(rows)
}

/// How many tokens of `user` work now.
pub async fn live_tokens(db: &mut Db, user: &str) -> Result<i64> {
    Ok(db
        .query_row(
            "SELECT COUNT(*) FROM api_tokens WHERE user_id = ? AND revoked_ms IS NULL \
         AND (expires_ms IS NULL OR expires_ms > ?)",
            params![user, now_ms()],
            |row| row.get(0),
        )
        .await?)
}

/// Revokes a token of `user` (any person's when `None`); whether there was one.
pub async fn revoke_token(db: &mut Db, user: Option<&str>, id: &str) -> Result<bool> {
    let gone = db
        .execute(
            "UPDATE api_tokens SET revoked_ms = ? WHERE id = ? AND revoked_ms IS NULL AND (?3 IS NULL OR user_id = ?3)",
            params![now_ms(), id, user],
        )
        .await?
        > 0;
    if gone {
        crate::agents::end(db, id).await?;
    }
    Ok(gone)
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
pub async fn backfill_due(db: &mut Db, clock: &Clock) -> Result<usize> {
    let query = "SELECT id, due_ms FROM tasks WHERE due_ms > 0 AND due_date IS NULL";
    let found: Vec<(String, i64)> = db.query_map(query, (), |row| Ok((row.get(0)?, row.get(1)?))).await?;
    for (id, due) in &found {
        if let Some((date, time)) = clock.split(*due) {
            db.execute(
                "UPDATE tasks SET due_date = ?, due_time = ? WHERE id = ?",
                params![date, time, id],
            )
            .await?;
        }
    }
    Ok(found.len())
}

/// The bytes of the attachments a person put (on a cloud hub: their account's storage, with their sent files).
pub async fn attachment_bytes(db: &mut Db, person: &str) -> Result<u64> {
    Ok(db
        .query_row(
            "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM attachments WHERE created_by = ?",
            [person],
            |row| row.get::<_, i64>(0),
        )
        .await?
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
pub async fn delete_account(db: &mut Db, person: &str) -> Result<Option<DeletedAccount>> {
    let mut tx = db.begin().await?;
    if !lock_person(&mut tx, person).await? {
        return Ok(None);
    }
    // Invitations waiting for this address go with it.
    tx.execute(
        "DELETE FROM email_space_invites WHERE email = (SELECT lower(email) FROM users WHERE id = ?)",
        [person],
    )
    .await?;
    let mut gone = DeletedAccount::default();
    let spaces: Vec<(String, String)> = {
        let query = "SELECT space_id, role FROM space_members WHERE user_id = ? ORDER BY space_id";
        tx.query_map(query, [person], |row| Ok((row.get(0)?, row.get(1)?)))
            .await?
    };
    for (space, role) in spaces {
        lock_space(&mut tx, &space).await?;
        let others: Vec<(String, String)> = {
            let query = "SELECT user_id, role FROM space_members WHERE space_id = ? AND user_id <> ? ORDER BY rowid";
            tx.query_map(query, params![space, person], |row| Ok((row.get(0)?, row.get(1)?)))
                .await?
        };
        if others.is_empty() {
            let query = "SELECT id FROM attachments WHERE task_id IN (SELECT id FROM tasks WHERE space_id = ?)";
            let files = tx.query_map(query, [&space], |row| row.get(0)).await?;
            gone.attachments.extend(files);
            let in_space = "IN (SELECT id FROM tasks WHERE space_id = ?)";
            for sql in [
                format!("DELETE FROM attachments WHERE task_id {in_space}"),
                format!("DELETE FROM comments WHERE task_id {in_space}"),
                format!("DELETE FROM member_task_plan WHERE task_id {in_space}"),
                format!("DELETE FROM member_task_rank WHERE task_id {in_space}"),
                "DELETE FROM tasks WHERE space_id = ?".to_string(),
                "DELETE FROM member_view_sort WHERE view IN (SELECT id FROM lists WHERE space_id = ?)".to_string(),
                "DELETE FROM lists WHERE space_id = ?".to_string(),
                "DELETE FROM space_invites WHERE space_id = ?".to_string(),
                "DELETE FROM email_space_invites WHERE space_id = ?".to_string(),
                "DELETE FROM person_invites WHERE space_id = ?".to_string(),
                "DELETE FROM space_members WHERE space_id = ?".to_string(),
                "DELETE FROM spaces WHERE id = ?".to_string(),
            ] {
                tx.execute(&sql, [&space]).await?;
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
            )
            .await?;
            owner = Some(heir);
        }
        tx.execute(
            "DELETE FROM space_members WHERE space_id = ? AND user_id = ?",
            params![space, person],
        )
        .await?;
        gone.shared.push((space, owner, Vec::new()));
    }
    // What they left in the spaces others keep, deleted tasks too: by no one known, and assigned to them no more.
    let marked = format!("%{person}%");
    let touched: Vec<Task> = {
        let query = "SELECT * FROM tasks WHERE created_by = ?1 OR remind_by = ?1 OR assignees LIKE ?2 OR subtasks LIKE ?2 OR attachments LIKE ?2 ORDER BY id";
        let query = &format!("{query}{}", tx.for_update());
        tx.query_map(query, params![person, marked], task_of).await?
    };
    let now = now_ms();
    for mut task in touched {
        remove_step_owner(&mut task, person);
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
            "UPDATE tasks SET created_by = ?, remind_by = ?, assignees = ?, subtasks = ?, attachments = ?, version = ?, \
             updated_ms = ? WHERE id = ?",
            params![
                task.created_by,
                task.remind_by,
                json_text(task.assignees.clone()),
                json_text(task.subtasks.clone()),
                json_text(task.attachments.clone()),
                task.version,
                task.updated_ms,
                task.id
            ],
        )
        .await?;
        let live: i64 = tx
            .query_row("SELECT deleted FROM tasks WHERE id = ?", [&task.id], |row| row.get(0))
            .await?;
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
        )
        .await?;
    }
    gone.devices = {
        let query = "SELECT id FROM devices WHERE user_id = ?";
        tx.query_map(query, [person], |row| row.get(0)).await?
    };
    tx.execute(
        "DELETE FROM idempotency WHERE principal IN (SELECT 'device:' || id FROM devices WHERE user_id = ?1) \
         OR principal IN (SELECT 'token:' || id FROM api_tokens WHERE user_id = ?1) OR principal LIKE ?2",
        params![person, marked],
    )
    .await?;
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
        "DELETE FROM member_task_rank WHERE person_id = ?1",
        "DELETE FROM member_view_sort WHERE person_id = ?1",
        "DELETE FROM users WHERE id = ?1",
    ] {
        tx.execute(sql, [person]).await?;
    }
    tx.commit().await?;
    Ok(Some(gone))
}

/// Ends every API token and connected assistant of `person` (their devices are `Db::remove_device`'s).
pub async fn revoke_everything(db: &mut Db, person: &str) -> crate::db::Result<()> {
    let now = now_ms();
    for sql in [
        "UPDATE integrations SET revoked_ms = ?1 WHERE user_id = ?2 AND revoked_ms IS NULL",
        "UPDATE api_tokens SET revoked_ms = ?1 WHERE user_id = ?2 AND revoked_ms IS NULL",
    ] {
        db.execute(sql, params![now, person]).await?;
    }
    for sql in [
        "DELETE FROM oauth_codes WHERE user_id = ?",
        "DELETE FROM oauth_tokens WHERE user_id = ?",
        "DELETE FROM signin_codes WHERE user_id = ?",
    ] {
        db.execute(sql, [person]).await?;
    }
    Ok(())
}

/// Everything `actor` can read, for them to keep: `{me, spaces, lists, tasks, comments, plan, attachments}`
/// (attachments as `{id, task_id, name, size, url}`, fetched with the same token).
pub async fn export(db: &mut Db, actor: &Actor, clock: &Clock) -> Result<Value> {
    let tasks = tasks_of(db, &actor.user_id).await?;
    let query = format!(
        "{COMMENT} JOIN tasks t ON t.id = c.task_id JOIN list_access a ON a.list_id = t.list_id AND a.user_id = ? \
         WHERE c.deleted = 0 AND t.deleted = 0 ORDER BY t.created_ms, t.rowid, c.created_ms, c.rowid"
    );
    let comments = db.query_map(&query, [&actor.user_id], comment_of).await?;
    let mut attachments = Vec::new();
    for task in &tasks {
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
    let plan: Vec<Value> = personal_plan(db, actor)
        .await?
        .into_iter()
        .map(|(task_id, day)| json!({"task_id": task_id, "day": day}))
        .collect();
    Ok(json!({
        "me": me_wire(db, &actor.user_id).await?,
        "exported_ms": now_ms(),
        "spaces": team_of(db, actor).await?,
        "lists": list_lists(db, actor).await?,
        "tasks": tasks.iter().map(|task| task.api(clock)).collect::<Vec<_>>(),
        "comments": comments,
        "plan": plan,
        "order": personal_order(db, actor).await?,
        "attachments": attachments,
    }))
}

#[cfg(test)]
mod clock_tests {
    use super::{Clock, utc};

    fn at(clock: &Clock, text: &str) -> String {
        utc(clock.parse_moment(text).unwrap()).as_str().unwrap().to_string()
    }

    #[test]
    fn a_time_is_read_where_the_person_is() {
        let kyiv = Clock::utc().in_zone(Some("Europe/Kyiv"));
        assert_eq!(kyiv.name, "Europe/Kyiv");
        assert_eq!(at(&kyiv, "2027-01-10T09:00"), "2027-01-10T07:00:00.000Z");
        assert_eq!(at(&kyiv, "2027-07-10T09:00"), "2027-07-10T06:00:00.000Z");
        // The zone in the text wins, and so does an offset.
        assert_eq!(
            at(&kyiv, "2027-01-10T09:00[America/New_York]"),
            "2027-01-10T14:00:00.000Z"
        );
        assert_eq!(at(&kyiv, "2027-01-10T09:00+05:00"), "2027-01-10T04:00:00.000Z");
        assert!(kyiv.parse_moment("2027-01-10T09:00[Nowhere/Here]").is_none());
        assert!(kyiv.parse_moment("tomorrow at nine").is_none());
        let day = kyiv.today().tomorrow().unwrap();
        assert_eq!(
            kyiv.parse_moment("tomorrow 09:00"),
            kyiv.moment(&day.to_string(), Some("09:00"))
        );
        // Unknown: as the hub.
        assert_eq!(Clock::utc().in_zone(Some("Nowhere/Here")).name, "UTC");
        assert_eq!(Clock::utc().in_zone(None).name, "UTC");
    }

    #[test]
    fn the_change_of_summer_time() {
        let kyiv = Clock::utc().in_zone(Some("Europe/Kyiv"));
        // 2027-03-28 03:00 becomes 04:00: 03:30 is not on the clock, and is taken as 04:30.
        assert_eq!(at(&kyiv, "2027-03-28T03:30"), "2027-03-28T01:30:00.000Z");
        // 2027-10-31 04:00 becomes 03:00: 03:30 comes twice, the first is meant.
        assert_eq!(at(&kyiv, "2027-10-31T03:30"), "2027-10-31T00:30:00.000Z");
        // A daily nine o'clock stays nine o'clock.
        let start = kyiv.parse_moment("2027-03-27T09:00").unwrap();
        let next = kyiv.next(start, "daily", start).unwrap();
        assert_eq!(kyiv.split(next), Some(("2027-03-28".into(), "09:00".into())));
        assert_eq!(next - start, 23 * 3600 * 1000);
    }
}

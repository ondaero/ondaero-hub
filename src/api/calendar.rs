// SPDX-License-Identifier: GPL-3.0-or-later
//! The person's connected calendars (`crate::calendar`) for assistants and the apps: which there are, their events in a
//! range of dates, and changes, which are planned from what is known here, shown, and then written to the provider.

use serde_json::{Value, json};

use super::ops::{boolean, integer, only, required, text};
use super::{Api, approval};
use crate::agents;
use crate::calendar::{self, Between, Calendar, Draft, Kept, Write};
use crate::db::Db;
use crate::py::Object;
use crate::tasks::{self, Actor, Clock, Error, Result, invalid};

/// The changes of events, which are shown before they are made.
pub const CHANGES: [&str; 3] = [
    "create_calendar_events",
    "update_calendar_events_preview",
    "delete_calendar_events_preview",
];

const EVENTS_MAX: usize = 25;
const PAGE: usize = 50;
const PAGE_MAX: usize = 200;
const DAYS_MAX: i32 = 400;
const OVERLAPS_MAX: usize = 5;
const DAY_MS: i64 = 24 * 3600 * 1000;

async fn clock(api: &Api, db: &mut Db, actor: &Actor) -> Result<Clock> {
    tasks::clock_of(db, &api.hub.config.clock, &actor.user_id).await
}

// Reading

/// `get_connected_calendars`.
pub async fn list(api: &Api, actor: &Actor) -> Result<Value> {
    let mut db = api.hub.db().await?;
    let clock = clock(api, &mut db, actor).await?;
    let own = agents::id_of(actor).is_none();
    let found = calendar::calendars_of(&mut db, actor).await?;
    let shown = found.iter().map(|calendar| {
        let mut out = json!({
            "calendar_id": calendar.id, "name": calendar.name, "provider": calendar.provider, "color": calendar.color,
            "time_zone": calendar.time_zone, "can_write": calendar.writable, "sends_invitations": calendar.invites,
            "state": calendar.state, "synced_at": calendar.synced_ms.map(tasks::utc),
        });
        if own {
            out["account_id"] = json!(calendar.account_id);
            out["shown"] = json!(calendar.shown);
            out["agents"] = json!(calendar.agents);
        }
        out
    });
    let mut out = json!({"calendars": shown.collect::<Vec<_>>(), "time_zone": clock.name});
    if own {
        let accounts = calendar::accounts(&mut db, &actor.user_id).await?;
        out["accounts"] = accounts
            .iter()
            .map(|account| {
                json!({"id": account.id, "provider": account.provider, "name": account.name,
                       "username": if account.provider == "ics" { "" } else { &account.username },
                       "state": account.state, "synced_at": account.synced_ms.map(tasks::utc)})
            })
            .collect();
        out["providers"] = json!({"caldav": true, "ics": true, "google": api.hub.calendar.settings.google.is_some()});
    }
    Ok(out)
}

fn cursor(text: &str) -> Option<(i64, String)> {
    let (start, id) = text.split_once('_')?;
    Some((start.parse().ok()?, id.to_string()))
}

/// `get_events_for_date_range`: from the start of the first day to the end of the last, where the person is.
pub async fn range(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(
        args,
        &["start_date", "end_date", "calendar_ids", "query", "limit", "cursor"],
    )?;
    let mut db = api.hub.db().await?;
    let clock = clock(api, &mut db, actor).await?;
    let date = |key: &str| -> Result<jiff::civil::Date> {
        let day = clock.parse_date(&required(args, key)?);
        let day = day.and_then(|day| day.parse().ok());
        day.ok_or_else(|| invalid(key, "a date as YYYY-MM-DD, today or tomorrow"))
    };
    let (first, last) = (date("start_date")?, date("end_date")?);
    let after = last.tomorrow().map_err(|_| invalid("end_date", "too late"))?;
    if last < first {
        return Err(invalid("end_date", "is before start_date"));
    }
    if (after - first).get_days() > DAYS_MAX {
        return Err(invalid("end_date", format!("at most {DAYS_MAX} days at once")));
    }
    let utc = Clock::utc();
    let edge = |clock: &Clock, day: jiff::civil::Date| clock.moment(&day.to_string(), None).unwrap_or_default();
    let (when, days) = (
        (edge(&clock, first), edge(&clock, after)),
        (edge(&utc, first), edge(&utc, after)),
    );
    let calendars: Vec<Calendar> = calendar::calendars_of(&mut db, actor)
        .await?
        .into_iter()
        .filter(|calendar| calendar.shown)
        .collect();
    let ids: Vec<String> = match args.get("calendar_ids") {
        None | Some(Value::Null) => calendars.iter().map(|calendar| calendar.id.clone()).collect(),
        Some(Value::Array(given)) => {
            let known = |id: &Value| calendars.iter().find(|calendar| *id == calendar.id.as_str());
            let found: Option<Vec<String>> = given.iter().map(|id| known(id).map(|found| found.id.clone())).collect();
            found.ok_or(Error::NotFound("calendar"))?
        }
        // From an address: one id, or several with commas.
        Some(Value::String(given)) => {
            let known = |id: &str| calendars.iter().find(|calendar| id == calendar.id);
            let found: Option<Vec<String>> = given
                .split(',')
                .map(|id| known(id).map(|found| found.id.clone()))
                .collect();
            found.ok_or(Error::NotFound("calendar"))?
        }
        Some(_) => return Err(invalid("calendar_ids", "a list of ids")),
    };
    let limit = integer(args, "limit")?.unwrap_or(PAGE as i64);
    let limit = usize::try_from(limit)
        .ok()
        .filter(|limit| (1..=PAGE_MAX).contains(limit))
        .ok_or_else(|| invalid("limit", format!("1 to {PAGE_MAX}")))?;
    let after = match text(args, "cursor")? {
        None => None,
        Some(text) => Some(cursor(&text).ok_or_else(|| invalid("cursor", "next_cursor of the page before"))?),
    };
    let query = text(args, "query")?.filter(|text| !text.trim().is_empty());
    let asked = Between {
        calendars: &ids,
        whole: agents::id_of(actor).is_none(),
        when,
        days,
        query: query.as_deref().map(str::trim),
        after,
        limit: limit + 1,
    };
    let mut found = calendar::events_between(&mut db, &asked).await?;
    let more = found.len() > limit;
    found.truncate(limit);
    let next = found.last().filter(|_| more);
    let next = next.map(|last| format!("{}_{}", last.event.start_ms, last.id));
    let own = agents::id_of(actor).is_none();
    let events: Vec<Value> = found
        .iter()
        .filter_map(|kept| {
            let calendar = calendars.iter().find(|calendar| calendar.id == kept.calendar_id)?;
            Some(calendar::wire(kept, calendar, &clock, own))
        })
        .collect();
    let mut out = json!({
        "start_date": first.to_string(), "end_date": last.to_string(), "time_zone": clock.name,
        "events": events, "next_cursor": next,
    });
    let (from, to) = calendar::window();
    if when.0 < from || when.1 > to {
        let day = |ms: i64| clock.split(ms).map(|(day, _)| day);
        out["covered"] = json!({"from": day(from), "to": day(to)});
    }
    let stale: Vec<&str> = calendars
        .iter()
        .filter(|calendar| calendar.state != "ok" && ids.contains(&calendar.id))
        .map(|calendar| calendar.name.as_str())
        .collect();
    if !stale.is_empty() {
        out["not_up_to_date"] = json!(stale);
    }
    Ok(out)
}

/// `get_calendar_event`. People's addresses only when asked for.
pub async fn one(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["event_id", "include_emails"])?;
    let id = required(args, "event_id")?;
    let mut db = api.hub.db().await?;
    let clock = clock(api, &mut db, actor).await?;
    let calendars = calendar::calendars_of(&mut db, actor).await?;
    let kept = calendar::event_of(&mut db, &calendars, &id).await?;
    let emails = boolean(args, "include_emails")? == Some(true) || agents::id_of(actor).is_none();
    Ok(calendar::wire(&kept, of(&calendars, &kept)?, &clock, emails))
}

fn of<'a>(calendars: &'a [Calendar], kept: &Kept) -> Result<&'a Calendar> {
    let found = calendars.iter().find(|calendar| calendar.id == kept.calendar_id);
    found.ok_or(Error::NotFound("event"))
}

// Planning a change

struct Step {
    calendar: Calendar,
    /// The event there is; none for a new one.
    kept: Option<Kept>,
    /// What it is to be; none to delete it.
    draft: Option<Draft>,
    uid: String,
    invite: bool,
    shown: Value,
}

pub struct Plan {
    steps: Vec<Step>,
}

impl Plan {
    pub fn changes(&self) -> Vec<Value> {
        self.steps.iter().map(|step| step.shown.clone()).collect()
    }

    fn invites(&self) -> bool {
        self.steps.iter().any(|step| step.invite)
    }
}

fn items(args: &Object) -> Result<Vec<&Object>> {
    only(args, &["events"])?;
    let items = args.get("events").and_then(Value::as_array);
    let items = items.filter(|items| (1..=EVENTS_MAX).contains(&items.len()));
    let items = items.ok_or_else(|| invalid("events", format!("give 1 to {EVENTS_MAX} events")))?;
    let objects: Option<Vec<&Object>> = items.iter().map(Value::as_object).collect();
    objects.ok_or_else(|| invalid("events", "expected objects"))
}

fn words(row: &Object, key: &str, most: usize) -> Result<Option<String>> {
    let Some(text) = text(row, key)? else {
        // `null` takes it away; a missing one leaves it.
        return Ok(row.contains_key(key).then(String::new));
    };
    let text = text.trim().to_string();
    if text.chars().count() > most {
        return Err(invalid(key, format!("at most {most} characters")));
    }
    Ok(Some(text))
}

fn people(row: &Object) -> Result<Option<Vec<String>>> {
    let wrong = || {
        invalid(
            "attendees",
            format!("e-mail addresses, at most {}", calendar::PEOPLE_MAX),
        )
    };
    let given = match row.get("attendees") {
        None => return Ok(None),
        Some(Value::Null) => return Ok(Some(Vec::new())),
        Some(Value::Array(given)) if given.len() <= calendar::PEOPLE_MAX => given,
        Some(_) => return Err(wrong()),
    };
    let mut out: Vec<String> = Vec::new();
    for mail in given {
        let mail = mail.as_str().and_then(tasks::clean_email).ok_or_else(wrong)?;
        if !out.contains(&mail) {
            out.push(mail);
        }
    }
    Ok(Some(out))
}

/// A moment in `clock`'s zone, and the zone written with it, if one is.
fn moment(row: &Object, key: &str, clock: &Clock) -> Result<Option<(i64, Option<String>)>> {
    let Some(given) = text(row, key)? else { return Ok(None) };
    let ms = clock.parse_moment(&given).ok_or_else(|| {
        invalid(
            key,
            "a moment as 2026-12-23T09:00 or 'tomorrow 09:00'; a date only with all_day",
        )
    })?;
    let zone = given.trim().strip_suffix(']').and_then(|text| text.split_once('['));
    Ok(Some((ms, zone.map(|(_, zone)| zone.to_string()))))
}

fn day(row: &Object, key: &str, clock: &Clock) -> Result<Option<i64>> {
    let Some(given) = text(row, key)? else { return Ok(None) };
    let day = clock.parse_date(&given).and_then(|day| Clock::utc().moment(&day, None));
    day.map(Some).ok_or_else(|| {
        invalid(
            key,
            "a date as YYYY-MM-DD (without a time, as the event lasts whole days)",
        )
    })
}

/// Sets when the event is from the fields given. A new start alone moves it, as long as it was.
fn set_when(draft: &mut Draft, row: &Object, clock: &Clock, new: bool) -> Result<()> {
    let all_day = boolean(row, "all_day")?.unwrap_or(draft.all_day);
    let given_zone = text(row, "time_zone")?;
    if let Some(zone) = &given_zone
        && !tasks::valid_time_zone(zone)
    {
        return Err(invalid("time_zone", "an IANA name such as Europe/Kyiv"));
    }
    if all_day && given_zone.is_some() {
        return Err(invalid("time_zone", "whole days have no time zone"));
    }
    let turned = all_day != draft.all_day;
    if (new || turned) && text(row, "start")?.is_none() {
        return Err(invalid("start", "is required"));
    }
    let lasted = draft.end_ms - draft.start_ms;
    if all_day {
        let start = day(row, "start", clock)?;
        // The last day is in it.
        let end = day(row, "end", clock)?.map(|last| last + DAY_MS);
        let lasted = if new || turned { DAY_MS } else { lasted };
        draft.end_ms = end.unwrap_or_else(|| start.map_or(draft.end_ms, |start| start + lasted));
        draft.start_ms = start.unwrap_or(draft.start_ms);
        draft.time_zone = "UTC".into();
    } else {
        let zone = given_zone.unwrap_or_else(|| {
            if new || turned || draft.time_zone.is_empty() {
                clock.name.clone()
            } else {
                draft.time_zone.clone()
            }
        });
        // Without an offset a time is where the person is; with time_zone given, there.
        let read = if row.contains_key("time_zone") {
            clock.in_zone(Some(&zone))
        } else {
            clock.clone()
        };
        let start = moment(row, "start", &read)?;
        let end = moment(row, "end", &read)?;
        if (new || turned) && end.is_none() {
            return Err(invalid("end", "is required"));
        }
        draft.time_zone = match &start {
            Some((_, Some(written))) if !row.contains_key("time_zone") => written.clone(),
            _ => zone,
        };
        let start = start.map(|(ms, _)| ms);
        draft.end_ms = end.map_or_else(|| start.map_or(draft.end_ms, |start| start + lasted), |(ms, _)| ms);
        draft.start_ms = start.unwrap_or(draft.start_ms);
    }
    draft.all_day = all_day;
    if draft.end_ms <= draft.start_ms && !(draft.end_ms == draft.start_ms && !new && lasted == 0) {
        return Err(invalid("end", "is not after the start"));
    }
    let (from, to) = calendar::window();
    if draft.start_ms < from || draft.end_ms > to {
        return Err(invalid("start", "from 60 days ago to 400 days ahead"));
    }
    Ok(())
}

fn fields(title: &str, draft: &Draft, people: &[Value], clock: &Clock) -> Value {
    let mut out = calendar::when(
        draft.all_day,
        draft.start_ms,
        draft.end_ms,
        Some(&draft.time_zone),
        clock,
    );
    out["title"] = json!(title);
    out["description"] = json!(draft.description);
    out["location"] = json!(draft.location);
    // Those there are by name; the new ones as they were given.
    out["attendees"] = draft
        .attendees
        .iter()
        .map(|mail| {
            let known = people.iter().find(|person| person["email"] == mail.as_str());
            known.map_or_else(|| json!(mail), |person| json!(calendar::called(person)))
        })
        .collect();
    out
}

/// What takes the same time in the calendars the caller sees.
async fn overlaps(
    db: &mut Db,
    calendars: &[Calendar],
    draft: &Draft,
    but: Option<&str>,
    clock: &Clock,
) -> Result<Vec<Value>> {
    if draft.all_day {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = calendars.iter().map(|calendar| calendar.id.clone()).collect();
    let asked = Between {
        calendars: &ids,
        whole: calendars.iter().all(|calendar| calendar.whole),
        when: (draft.start_ms, draft.end_ms),
        days: (0, 0),
        query: None,
        after: None,
        limit: 50,
    };
    Ok(calendar::events_between(db, &asked)
        .await?
        .into_iter()
        .filter(|kept| kept.event.busy && but != Some(kept.id.as_str()) && kept.event.end_ms > draft.start_ms)
        .take(OVERLAPS_MAX)
        .map(|kept| {
            let event = &kept.event;
            let whole = calendars
                .iter()
                .any(|calendar| calendar.id == kept.calendar_id && calendar.whole);
            let hidden = event.private && !whole;
            let zone = event.time_zone.as_deref().filter(|_| !hidden);
            let mut out = calendar::when(false, event.start_ms, event.end_ms, zone, clock);
            out["title"] = json!(if hidden { calendar::BUSY } else { &event.title });
            out
        })
        .collect())
}

/// Works out what a change does, and that it may be done: nothing is written, nobody is asked.
pub async fn plan(api: &Api, actor: &Actor, tool: &str, args: &Object) -> Result<Plan> {
    let rows = items(args)?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let calendars = calendar::calendars_of(db, actor).await?;
    let (_, may_write) = calendar::reach(db, actor).await?;
    if !may_write {
        return Err(if actor.write {
            Error::Forbidden("the person lets this connection only read their calendars".into())
        } else {
            Error::Scope
        });
    }
    let clock = clock(api, db, actor).await?;
    let mut steps: Vec<Step> = Vec::new();
    for row in rows {
        let step = match tool {
            "create_calendar_events" => new_event(db, actor, &calendars, row, &clock).await?,
            _ => known_event(db, &calendars, row, &clock, tool == "update_calendar_events_preview").await?,
        };
        let twice = steps.iter().any(|known| match (&known.kept, &step.kept) {
            (Some(a), Some(b)) => a.id == b.id,
            (None, None) => known.uid == step.uid,
            _ => false,
        });
        if twice {
            return Err(invalid(
                "events",
                "one change per event, and a request_id of its own for each new one",
            ));
        }
        steps.push(step);
    }
    Ok(Plan { steps })
}

fn writable(calendar: &Calendar) -> Result<()> {
    if calendar.writable {
        Ok(())
    } else {
        Err(Error::Forbidden(format!(
            "the calendar {} is only to be read",
            calendar.name
        )))
    }
}

async fn new_event(db: &mut Db, actor: &Actor, calendars: &[Calendar], row: &Object, clock: &Clock) -> Result<Step> {
    only(
        row,
        &[
            "calendar_id",
            "title",
            "start",
            "end",
            "all_day",
            "time_zone",
            "description",
            "location",
            "attendees",
            "send_invitations",
            "request_id",
        ],
    )?;
    let calendar = match text(row, "calendar_id")? {
        Some(id) => calendars
            .iter()
            .find(|calendar| calendar.id == id)
            .ok_or(Error::NotFound("calendar"))?,
        None => {
            let mut fit = calendars.iter().filter(|calendar| calendar.writable && calendar.shown);
            match (fit.next(), fit.next()) {
                (Some(only), None) => only,
                (None, _) => return Err(Error::NotFound("calendar that may be written to")),
                _ => {
                    return Err(invalid(
                        "calendar_id",
                        "there are several: name one (get_connected_calendars)",
                    ));
                }
            }
        }
    };
    writable(calendar)?;
    if !calendar.shown {
        return Err(invalid("calendar_id", "the person hid this calendar"));
    }
    let request = required(row, "request_id")?;
    if request.is_empty() || request.len() > 200 {
        return Err(invalid("request_id", "1 to 200 characters"));
    }
    let mut draft = Draft {
        title: words(row, "title", calendar::TITLE_MAX)?.unwrap_or_default(),
        description: words(row, "description", calendar::DESCRIPTION_MAX)?.unwrap_or_default(),
        location: words(row, "location", calendar::TITLE_MAX)?.unwrap_or_default(),
        all_day: false,
        start_ms: 0,
        end_ms: 0,
        time_zone: String::new(),
        attendees: people(row)?.unwrap_or_default(),
    };
    if draft.title.is_empty() {
        return Err(invalid("title", "is required"));
    }
    set_when(&mut draft, row, clock, true)?;
    let invite = invites(row, calendar, &draft.attendees, false)?;
    let mut shown = json!({"action": "create", "calendar": calendar.name, "title": draft.title,
                           "before": null, "after": fields(&draft.title, &draft, &[], clock)});
    shown["invitations_to"] = json!(if invite { draft.attendees.clone() } else { Vec::new() });
    shown["overlaps"] = json!(overlaps(db, calendars, &draft, None, clock).await?);
    let uid = calendar::uid(&calendar.id, &actor.eyes, &request);
    Ok(Step {
        calendar: calendar.clone(),
        kept: None,
        draft: Some(draft),
        uid,
        invite,
        shown,
    })
}

/// Whether the people of an event are told of this change; refused where that cannot be as asked.
fn invites(row: &Object, calendar: &Calendar, people: &[String], known: bool) -> Result<bool> {
    let send = boolean(row, "send_invitations")? == Some(true);
    if send && people.is_empty() {
        return Ok(false);
    }
    if send && !calendar.invites {
        return Err(invalid(
            "send_invitations",
            "this calendar's server sends no invitations: tell the people yourself",
        ));
    }
    if !send && known && calendar.provider == "caldav" && calendar.invites {
        return Err(invalid(
            "send_invitations",
            "this calendar's server tells the event's people of every change by itself: only true is possible here",
        ));
    }
    Ok(send)
}

async fn known_event(db: &mut Db, calendars: &[Calendar], row: &Object, clock: &Clock, update: bool) -> Result<Step> {
    let names = ["event_id", "expected_version", "send_invitations"];
    let changes = [
        "title",
        "start",
        "end",
        "all_day",
        "time_zone",
        "description",
        "location",
        "attendees",
    ];
    if update {
        only(row, &[&names[..], &changes].concat())?;
        if !changes.iter().any(|key| row.contains_key(*key)) {
            return Err(invalid("events", "nothing to change"));
        }
    } else {
        only(row, &names)?;
    }
    let kept = calendar::event_of(db, calendars, &required(row, "event_id")?).await?;
    let calendar = of(calendars, &kept)?;
    writable(calendar)?;
    let event = &kept.event;
    if event.private && !calendar.whole {
        return Err(Error::Forbidden(
            "this event is private: only the person sees and changes it, in their calendar".into(),
        ));
    }
    if !event.mine {
        return Err(Error::Forbidden(format!(
            "“{}” is an invitation from someone else: the person answers it in their calendar",
            event.title
        )));
    }
    if integer(row, "expected_version")? != Some(kept.version) {
        return Err(invalid(
            "expected_version",
            format!("the event is at version {}: read it again", kept.version),
        ));
    }
    let there: Vec<String> = event
        .attendees
        .iter()
        .filter_map(|person| person["email"].as_str().map(str::to_string))
        .collect();
    let old = Draft {
        title: event.title.clone(),
        description: event.description.clone(),
        location: event.location.clone(),
        all_day: event.all_day,
        start_ms: event.start_ms,
        end_ms: event.end_ms,
        time_zone: event.time_zone.clone().unwrap_or_else(|| "UTC".into()),
        attendees: there.clone(),
    };
    let before = fields(&old.title, &old, &event.attendees, clock);
    let mut told = there.clone();
    let mut shown = json!({"event_id": kept.id, "version": kept.version, "calendar": calendar.name,
                           "title": event.title, "recurring": event.recurring});
    let mut draft = None;
    if update {
        let mut new = old.clone();
        if let Some(title) = words(row, "title", calendar::TITLE_MAX)? {
            if title.is_empty() {
                return Err(invalid("title", "an event keeps a title"));
            }
            new.title = title;
        }
        if let Some(text) = words(row, "description", calendar::DESCRIPTION_MAX)? {
            new.description = text;
        }
        if let Some(text) = words(row, "location", calendar::TITLE_MAX)? {
            new.location = text;
        }
        if let Some(people) = people(row)? {
            told.extend(people.iter().filter(|mail| !there.contains(mail)).cloned());
            new.attendees = people;
        }
        if ["start", "end", "all_day", "time_zone"]
            .iter()
            .any(|key| row.contains_key(*key))
        {
            set_when(&mut new, row, clock, false)?;
        }
        if new == old {
            return Err(invalid("events", format!("“{}” is like this already", event.title)));
        }
        let after = fields(&new.title, &new, &event.attendees, clock);
        let (mut from, mut to) = (Object::new(), Object::new());
        for (key, value) in before.as_object().into_iter().flatten() {
            if *value != after[key] {
                from.insert(key.clone(), value.clone());
                to.insert(key.clone(), after[key].clone());
            }
        }
        shown["action"] = json!("update");
        shown["before"] = Value::Object(from);
        shown["after"] = Value::Object(to);
        if (new.start_ms, new.end_ms) != (old.start_ms, old.end_ms) {
            shown["overlaps"] = json!(overlaps(db, calendars, &new, Some(&kept.id), clock).await?);
        }
        draft = Some(new);
    } else {
        shown["action"] = json!("delete");
        shown["before"] = before;
        shown["after"] = Value::Null;
    }
    let invite = invites(row, calendar, &told, !there.is_empty())?;
    let names: Vec<String> = told
        .iter()
        .map(|mail| {
            let person = event.attendees.iter().find(|person| person["email"] == mail.as_str());
            person.map_or_else(|| mail.clone(), calendar::called)
        })
        .collect();
    shown["invitations_to"] = json!(if invite { names } else { Vec::new() });
    Ok(Step {
        calendar: calendar.clone(),
        kept: Some(kept),
        draft,
        uid: String::new(),
        invite,
        shown,
    })
}

// Making it

/// Creates events at once; with invitations, or where the person approves every change, it is shown first.
pub async fn create(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    let tool = "create_calendar_events";
    let plan = plan(api, actor, tool, args).await?;
    if actor.approval || plan.invites() {
        return approval::propose(api, actor, tool, args, plan.changes()).await;
    }
    apply(api, actor, plan).await
}

pub async fn preview(api: &Api, actor: &Actor, tool: &str, args: &Object) -> Result<Value> {
    let plan = plan(api, actor, tool, args).await?;
    approval::propose(api, actor, tool, args, plan.changes()).await
}

/// Writes the plan to the providers, one event after the other. There is no taking back what a provider did, so the
/// answer says of each how it went; after one that failed the rest is not tried.
pub async fn apply(api: &Api, actor: &Actor, plan: Plan) -> Result<Value> {
    let mut out = Vec::new();
    let mut done = 0;
    let all = plan.steps.len();
    let mut failed = false;
    for step in &plan.steps {
        let title = step.shown["title"].clone();
        if failed {
            out.push(json!({"title": title, "state": "not_tried"}));
            continue;
        }
        match make(api, actor, step).await {
            Ok(value) => {
                done += 1;
                out.push(value);
            }
            Err(error @ Error::Db(_)) => return Err(error),
            Err(error) if done == 0 => return Err(error),
            Err(error) => {
                failed = true;
                let error = super::Problem::of(api, error).body["error"].clone();
                out.push(json!({"title": title, "state": "failed", "error": error}));
            }
        }
    }
    Ok(json!({"applied": true, "complete": done == all, "events": out}))
}

async fn make(api: &Api, actor: &Actor, step: &Step) -> Result<Value> {
    let hub = &api.hub;
    let calendar = &step.calendar;
    let (remote, instance, state) = match (&step.kept, &step.draft) {
        (None, Some(draft)) => {
            let place = calendar::place(calendar, &step.uid)?;
            let known = calendar::event_at(&mut hub.db().await?, &calendar.id, &place, "").await?;
            if let Some(known) = known {
                return made(api, actor, calendar, &known, "exists").await;
            }
            let write = Write::Create { uid: &step.uid, draft };
            match calendar::write(hub, calendar, write, step.invite).await {
                Ok(()) => (place, String::new(), "created"),
                // Made by an earlier try whose answer was lost.
                Err(Error::Calendar(calendar::Trouble::Changed)) => {
                    let known = calendar::event_at(&mut hub.db().await?, &calendar.id, &place, "").await?;
                    let Some(known) = known else {
                        return Err(invalid(
                            "request_id",
                            "an event was made for it and deleted: use a new one",
                        ));
                    };
                    return made(api, actor, calendar, &known, "exists").await;
                }
                Err(error) => return Err(error),
            }
        }
        (Some(kept), draft) => {
            // A step before this one may have changed another occurrence of the same event: the event is as it was
            // read, its ETag is not.
            let calendars = std::slice::from_ref(calendar);
            let mut now = calendar::event_of(&mut hub.db().await?, calendars, &kept.id)
                .await?
                .event;
            let etag = std::mem::replace(&mut now.etag, kept.event.etag.clone());
            if now != kept.event {
                return Err(calendar::Trouble::Changed.into());
            }
            now.etag = etag;
            let write = match draft {
                Some(draft) => Write::Update { event: &now, draft },
                None => Write::Delete { event: &now },
            };
            calendar::write(hub, calendar, write, step.invite).await?;
            let state = if draft.is_some() { "updated" } else { "deleted" };
            (kept.event.remote.clone(), kept.event.instance.clone(), state)
        }
        (None, None) => return Err(Error::NotFound("event")),
    };
    let mut db = hub.db().await?;
    let action = match state {
        "created" => "event_created",
        "updated" => "event_changed",
        _ => "event_deleted",
    };
    agents::did(&mut db, actor, action, None, None).await?;
    if state == "deleted" {
        return Ok(json!({"title": step.shown["title"], "state": state}));
    }
    let now = calendar::event_at(&mut db, &calendar.id, &remote, &instance).await?;
    drop(db);
    match now {
        Some(now) => made(api, actor, calendar, &now, state).await,
        // Written, but the calendar could not be read again yet.
        None => Ok(json!({"title": step.shown["title"], "state": state, "event": null})),
    }
}

async fn made(api: &Api, actor: &Actor, calendar: &Calendar, kept: &Kept, state: &str) -> Result<Value> {
    let mut db = api.hub.db().await?;
    let clock = clock(api, &mut db, actor).await?;
    let event = calendar::wire(kept, calendar, &clock, false);
    Ok(json!({"title": event["title"], "state": state, "event": event}))
}

// The person's own app

pub async fn connect(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    agents::own_app(actor)?;
    let person = &actor.user_id;
    match required(args, "provider")?.as_str() {
        "caldav" => {
            only(args, &["provider", "address", "username", "password"])?;
            let (address, username) = (required(args, "address")?, required(args, "username")?);
            let password = required(args, "password")?;
            if username.trim().is_empty() || username.len() > 300 || password.is_empty() || password.len() > 1000 {
                return Err(invalid("username", "a name and a password are needed"));
            }
            calendar::connect_caldav(&api.hub, person, &address, username.trim(), password.trim()).await?;
        }
        "ics" => {
            only(args, &["provider", "address"])?;
            calendar::connect_feed(&api.hub, person, &required(args, "address")?).await?;
        }
        "google" => {
            only(args, &["provider"])?;
            return Ok(json!({"open": calendar::ask_google(&api.hub, person)?}));
        }
        _ => return Err(invalid("provider", "caldav, ics or google")),
    }
    list(api, actor).await
}

pub async fn finish_google(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    agents::own_app(actor)?;
    only(args, &["state", "code"])?;
    let (state, code) = (required(args, "state")?, required(args, "code")?);
    calendar::finish_google(&api.hub, &actor.user_id, &state, &code).await?;
    list(api, actor).await
}

pub async fn disconnect(api: &Api, actor: &Actor, id: &str) -> Result<Value> {
    agents::own_app(actor)?;
    calendar::disconnect(&api.hub, &actor.user_id, id).await?;
    list(api, actor).await
}

/// Reads the person's accounts now; how that went is in each account's state.
pub async fn sync(api: &Api, actor: &Actor) -> Result<Value> {
    agents::own_app(actor)?;
    let accounts = calendar::accounts(&mut api.hub.db().await?, &actor.user_id).await?;
    for account in accounts {
        // Pressed again and again, it asks the provider once in a while.
        if account.synced_ms.is_some_and(|at| at > crate::store::now_ms() - 15_000) {
            continue;
        }
        if let Err(error @ Error::Db(_)) = calendar::sync(&api.hub, &account.id, false).await {
            return Err(error);
        }
    }
    list(api, actor).await
}

pub async fn choose(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    agents::own_app(actor)?;
    only(args, &["shown", "agents"])?;
    let agents = text(args, "agents")?;
    if agents
        .as_deref()
        .is_some_and(|word| !matches!(word, "off" | "read" | "write"))
    {
        return Err(invalid("agents", "off, read or write"));
    }
    calendar::choose(&api.hub, &actor.user_id, id, boolean(args, "shown")?, agents.as_deref()).await?;
    list(api, actor).await
}

/// The person's calendars and their events, for the copy of everything they take with them.
pub async fn export(api: &Api, actor: &Actor) -> Result<Value> {
    let mut db = api.hub.db().await?;
    let clock = clock(api, &mut db, actor).await?;
    let calendars = calendar::calendars_of(&mut db, actor).await?;
    let ids: Vec<String> = calendars.iter().map(|calendar| calendar.id.clone()).collect();
    let all = (i64::MIN / 2, i64::MAX / 2);
    let asked = Between {
        calendars: &ids,
        whole: agents::id_of(actor).is_none(),
        when: all,
        days: all,
        query: None,
        after: None,
        limit: 100_000,
    };
    let events = calendar::events_between(&mut db, &asked).await?;
    let events: Vec<Value> = events
        .iter()
        .filter_map(|kept| Some(calendar::wire(kept, of(&calendars, kept).ok()?, &clock, true)))
        .collect();
    let calendars: Vec<Value> = calendars
        .iter()
        .map(|calendar| json!({"calendar_id": calendar.id, "name": calendar.name, "provider": calendar.provider}))
        .collect();
    Ok(json!({"calendars": calendars, "events": events}))
}

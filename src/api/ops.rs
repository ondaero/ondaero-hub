// SPDX-License-Identifier: GPL-3.0-or-later
//! The operations REST and MCP share: each reads its arguments from a JSON object, checks them, runs the `tasks`
//! function and, for a change, tells the devices. A REST body and an MCP tool's arguments
//! use the same names.

use crate::db::{Db, OptionalExtension};
use serde_json::{Value, json};

use super::Api;
use crate::agents;
use crate::py::Object;
use crate::tasks::{self, Actor, Change, Changed, Clock, Error, NewTask, Patch, Query, Result, invalid};
use crate::work;

/// People invited to a board as it is made.
const MEMBERS_MAX: usize = 50;

/// Reads with a database connection of its own.
macro_rules! reading {
    ($api:expr, $actor:expr, |$db:ident, $clock:tt| $work:expr) => {{
        let mut held = $api.hub.db().await?;
        let $db = &mut held;
        let $clock = &tasks::clock_of($db, &$api.hub.config.clock, &$actor.user_id).await?;
        $work
    }};
}

/// A change of a task; the devices of its space hear of it before the answer goes.
macro_rules! changing {
    ($api:expr, $actor:expr, $action:expr, |$db:ident, $clock:tt| $work:expr) => {{
        let mut held = $api.hub.db().await?;
        let result = {
            let $db = &mut held;
            let $clock = &tasks::clock_of($db, &$api.hub.config.clock, &$actor.user_id).await?;
            $work
        };
        told($api, &mut held, $actor, $action, result).await
    }};
}

pub(super) async fn visible_space(db: &mut Db, actor: &Actor, list: &str) -> Result<String> {
    Ok(db
        .query_row(
            &format!(
                "SELECT space_id FROM {} WHERE list_id=? AND user_id=?",
                agents::lists_view(&actor.eyes)
            ),
            [list, &actor.eyes],
            |row| row.get(0),
        )
        .await?)
}

async fn told(api: &Api, db: &mut Db, actor: &Actor, action: &str, result: Result<Changed>) -> Result<Changed> {
    let mut changed = match result {
        Err(Error::Conflict(mut task)) => {
            task.space_id = visible_space(db, actor, &task.list_id).await?;
            return Err(Error::Conflict(task));
        }
        result => result?,
    };
    if !changed.same {
        api.hub.task_changed(db, &changed).await;
        agents::did(db, actor, action, Some(&changed.task.list_id), Some(&changed.task.id)).await?;
    }
    changed.task.space_id = visible_space(db, actor, &changed.task.list_id).await?;
    Ok(changed)
}

/// Only these keys: a misspelt one is an error, not silently nothing.
pub fn only(args: &Object, allowed: &[&str]) -> Result<()> {
    match args.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(invalid(key, format!("unknown field; known: {}", allowed.join(", ")))),
        None => Ok(()),
    }
}

/// A true/false field: missing (or `null`) is `None`.
pub fn boolean(args: &Object, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(key, "true or false")),
    }
}

/// A string field: missing (or `null`) is `None`.
pub fn text(args: &Object, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(invalid(key, "a string")),
    }
}

pub fn required(args: &Object, key: &str) -> Result<String> {
    text(args, key)?.ok_or_else(|| invalid(key, "is required"))
}

pub fn integer(args: &Object, key: &str) -> Result<Option<i64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(|| invalid(key, "a whole number")),
        Some(Value::String(text)) => text
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| invalid(key, "a whole number")),
        Some(_) => Err(invalid(key, "a whole number")),
    }
}

fn today(clock: &Clock) -> Value {
    let day = clock.today();
    json!({"date": day.to_string(), "weekday": day.strftime("%A").to_string(), "time_zone": clock.name})
}

/// The lists the caller sees, with today's date in their time zone.
pub async fn lists(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, actor, |db, clock| {
        Ok(
            json!({"lists": tasks::list_lists(db, actor).await?, "layouts":tasks::list_layouts(db, actor).await?, "today": today(clock)}),
        )
    })
}

/// The board of this name an agent already has in the space.
pub(super) async fn known_list(
    db: &mut Db,
    actor: &Actor,
    name: &str,
    space: Option<&str>,
) -> Result<Option<tasks::List>> {
    let (true, Some(space)) = (actor.limited, space) else {
        return Ok(None);
    };
    let wanted = crate::py::clean(name, tasks::LIST_NAME_MAX).to_lowercase();
    Ok(tasks::lists_of(db, &actor.eyes)
        .await?
        .into_iter()
        .find(|list| list.space_id == space && list.name.to_lowercase() == wanted))
}

/// Who `members` invites to a new board, as `(person, role)`: only people the caller sees already, so nobody learns
/// from the answer who else there is.
async fn members_of(db: &mut Db, actor: &Actor, args: &Object) -> Result<Vec<(String, String)>> {
    let given = match args.get("members") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(given)) if given.len() <= MEMBERS_MAX => given,
        Some(_) => return Err(invalid("members", format!("a list of at most {MEMBERS_MAX}"))),
    };
    let seen = seen_people(db, actor).await?;
    let mut out: Vec<(String, String)> = Vec::new();
    for member in given {
        let member = member
            .as_object()
            .ok_or_else(|| invalid("members", "expected objects"))?;
        only(member, &["person_id", "role"])?;
        let person = required(member, "person_id")?;
        let role = text(member, "role")?.unwrap_or_else(|| "editor".into());
        if !matches!(role.as_str(), "editor" | "viewer") {
            return Err(invalid("role", "editor or viewer"));
        }
        let known = seen["people"].as_array().into_iter().flatten();
        if person == actor.user_id || !known.into_iter().any(|known| known["id"] == person.as_str()) {
            return Err(Error::NotFound("person"));
        }
        if out.iter().any(|(known, _)| *known == person) {
            return Err(invalid("members", "a person is there twice"));
        }
        out.push((person, role));
    }
    Ok(out)
}

/// `{"name", "space_id"?, "columns"?, "members"?}`. All of it is made or nothing.
pub async fn create_list(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "space_id", "columns", "members"])?;
    let name = required(args, "name")?;
    let space = text(args, "space_id")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    if let Some(columns) = args.get("columns")
        && tasks::clean_columns(columns).is_none()
    {
        return Err(invalid("columns", "a list of {name}"));
    }
    let members = members_of(db, actor, args).await?;
    // An agent that asks again gets the board it has, not a second one of the same name.
    if let Some(list) = known_list(db, actor, &name, space.as_deref()).await? {
        return Ok(json!({"id": list.id, "name": list.name, "space_id": list.space_id,
                         "columns": list.columns_wire(), "created": false}));
    }
    let mut tx = db.begin().await?;
    let list = tasks::create_list(&mut tx, actor, &name, space.as_deref()).await?;
    let changed = match args.get("columns") {
        Some(columns) => Some(tasks::update_list(&mut tx, actor, &list.id, None, Some(columns)).await?),
        None => None,
    };
    // An integration is never more than an editor in a space; here the person's own right counts, and those they
    // invite must accept.
    let person = Actor::person(&actor.user_id, actor.write, actor.principal.clone());
    let (mut asked, mut invited) = (Vec::new(), Vec::new());
    for (id, role) in &members {
        let sent = tasks::board_invite(&mut tx, &person, &list.id, Some(id), None, role).await?;
        let state = if sent.is_some() { "invited" } else { "has_access" };
        asked.push(json!({"person_id": id, "role": role, "state": state}));
        invited.extend(sent);
    }
    agents::did(&mut tx, actor, "board_created", Some(&list.id), None).await?;
    tx.commit().await?;
    api.hub.list_changed(db, &list).await;
    let list = match changed {
        Some(changed) => {
            api.hub.list_put(db, &changed).await;
            changed.list
        }
        None => list,
    };
    if !invited.is_empty() {
        api.hub
            .send_users(&api.hub.lock(), &invited, &json!({"t": "team_invites_changed"}));
    }
    let mut out = json!({"id": list.id, "name": list.name, "space_id": list.space_id, "columns": list.columns_wire(),
                         "created": true});
    if !asked.is_empty() {
        out["members"] = json!(asked);
    }
    Ok(out)
}

/// The tags on the tasks the caller sees, the most used first: a tag is there as long as a task has it.
pub async fn list_tags(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["space_id"])?;
    let space = text(args, "space_id")?;
    reading!(api, actor, |db, _| {
        if let Some(space) = &space
            && !tasks::spaces(db, &actor.eyes)
                .await?
                .iter()
                .any(|(id, _, _)| id == space)
        {
            return Err(Error::NotFound("space"));
        }
        Ok(json!({"tags": tasks::tags_seen(db, &actor.eyes, space.as_deref()).await?}))
    })
}

/// Renames a list or gives it new columns (`columns` replaces them all); the tasks of a column that is gone move to
/// the first one left. The space's devices hear of those tasks and then of the list.
pub async fn update_list(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["name", "columns"])?;
    let name = match args.get("name") {
        Some(Value::Null) => return Err(invalid("name", "a list keeps a name")),
        _ => text(args, "name")?,
    };
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let changed = tasks::update_list(db, actor, id, name.as_deref(), args.get("columns")).await?;
    api.hub.list_put(db, &changed).await;
    agents::did(db, actor, "board_changed", Some(id), None).await?;
    let list = &changed.list;
    Ok(
        json!({"id": list.id, "name": list.name, "space_id": visible_space(db,actor,&list.id).await?, "columns": list.columns_wire()}),
    )
}

/// Deletes a list and its tasks; nothing to do (already gone, or not the caller's to see) is fine too.
pub async fn delete_list(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    agents::not_limited(actor)?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    if let Some(gone) = tasks::delete_list(db, actor, id, crate::store::now_ms()).await? {
        api.hub.list_deleted(db, &gone).await;
        agents::did(db, actor, "board_deleted", Some(id), None).await?;
    }
    Ok(())
}

async fn seen_people(db: &mut Db, actor: &Actor) -> Result<Value> {
    let team = tasks::team_of(db, actor).await?;
    let mut people: Vec<Value> = Vec::new();
    for member in team["members"].as_array().into_iter().flatten() {
        if !people.iter().any(|known| known["id"] == member["person_id"]) {
            people.push(json!({"id": member["person_id"], "name": member["name"]}));
        }
    }
    Ok(json!({"people": people}))
}

/// Everyone on this hub (on a cloud hub, everyone the caller knows), to put in a space.
pub async fn people(api: &Api, actor: &Actor) -> Result<Value> {
    if actor.limited {
        // An integration: only the people of the spaces it sees.
        return reading!(api, actor, |db, _| seen_people(db, actor).await);
    }
    if api.hub.is_cloud() {
        if agents::id_of(actor).is_some() {
            // Nor anyone of a space its owner closed to integrations.
            return reading!(api, actor, |db, _| seen_people(db, actor).await);
        }
        // A cloud hub: only the caller and the people they share a space with.
        return reading!(api, actor, |db, _| {
            Ok(json!({"people": tasks::people_of(db, &actor.user_id).await?}))
        });
    }
    reading!(api, actor, |db, _| Ok(json!({"people": tasks::people(db).await?})))
}

/// The caller's spaces and their people.
pub async fn spaces(api: &Api, actor: &Actor) -> Result<Value> {
    let mut team = reading!(api, actor, |db, _| tasks::team_of(db, actor).await)?;
    if actor.limited {
        // Who it acts for, not how to write to them.
        team["me"]["email"] = Value::Null;
    }
    Ok(team)
}

/// How a team is doing (`team::overview`), over the last `days` days.
pub async fn team_overview(api: &Api, actor: &Actor, space: &str, args: &Object) -> Result<Value> {
    only(args, &["days"])?;
    let days = integer(args, "days")?;
    reading!(api, actor, |db, clock| super::team::overview(
        db, actor, clock, space, days
    )
    .await)
}

pub async fn create_space(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    create_space_once(api, actor, args, None).await.map(|(value, _)| value)
}

pub async fn create_space_once(api: &Api, actor: &Actor, args: &Object, key: Option<&str>) -> Result<(Value, bool)> {
    only(args, &["name"])?;
    let name = required(args, "name")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    if let Some(id) = agents::id_of(actor)
        && !agents::may_create_spaces(db, id).await?
    {
        return Err(Error::Forbidden(
            "this integration may not make spaces: the person allows it in Settings, Integrations".into(),
        ));
    }
    let (space, list, replayed) = tasks::create_space_once(db, actor, &name, key).await?;
    if !replayed {
        agents::did(db, actor, "space_created", Some(&list.id), None).await?;
        api.hub.member_put(db, &space, &actor.user_id, true).await;
    }
    Ok((
        json!({"id":space,"name":crate::py::clean(&name,tasks::LIST_NAME_MAX),"list":{"id":list.id,"name":list.name}}),
        replayed,
    ))
}

pub async fn set_member(api: &Api, actor: &Actor, space: &str, person: &str, args: &Object) -> Result<Value> {
    agents::not_limited(actor)?;
    only(args, &["role"])?;
    let role = required(args, "role")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let new = if api.hub.is_cloud() || space.starts_with("board:") {
        tasks::change_role(db, actor, space, person, &role).await?;
        false
    } else {
        tasks::set_member(db, actor, space, person, &role).await?
    };
    api.hub.member_put(db, space, person, new).await;
    Ok(tasks::member_wire(db, space, person).await?.unwrap_or_default())
}

pub async fn remove_member(api: &Api, actor: &Actor, space: &str, person: &str) -> Result<()> {
    agents::not_limited(actor)?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let changed = tasks::remove_member(db, actor, space, person).await?;
    api.hub.member_removed(db, space, person, &changed).await;
    Ok(())
}

pub async fn list_personal_plan(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, actor, |db, clock| {
        let tasks: Vec<Value> = tasks::personal_plan(db, actor)
            .await?
            .into_iter()
            .map(|(task_id, day)| json!({"task_id":task_id,"day":day}))
            .collect();
        Ok(json!({"tasks":tasks,"today":today(clock)}))
    })
}

pub async fn set_layout(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["layout"])?;
    let layout = text(args, "layout")?.ok_or_else(|| invalid("layout", "required"))?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let event = tasks::set_layout(db, actor, id, &layout).await?;
    api.hub
        .send_users(&api.hub.lock(), std::slice::from_ref(&actor.user_id), &event);
    Ok(event)
}

pub async fn personal_order(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, actor, |db, _| tasks::personal_order(db, actor).await)
}

pub async fn set_sort(api: &Api, actor: &Actor, view: &str, args: &Object) -> Result<Value> {
    only(args, &["sort"])?;
    let sort = text(args, "sort")?.ok_or_else(|| invalid("sort", "required"))?;
    let mut db = api.hub.db().await?;
    let event = tasks::set_sort(&mut db, actor, view, &sort).await?;
    api.hub
        .send_users(&api.hub.lock(), std::slice::from_ref(&actor.user_id), &event);
    Ok(event)
}

pub async fn set_day_rank(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["rank"])?;
    if !args.contains_key("rank") {
        return Err(invalid("rank", "is required (null takes its place away)"));
    }
    let rank = text(args, "rank")?;
    let mut db = api.hub.db().await?;
    let event = tasks::set_day_rank(&mut db, actor, id, rank.as_deref()).await?;
    api.hub
        .send_users(&api.hub.lock(), std::slice::from_ref(&actor.user_id), &event);
    Ok(event)
}

/// Puts a task somewhere else in its list, column or another list.
pub async fn move_task(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["rank", "list_id", "column_id"])?;
    let place = tasks::Place::of(args)?;
    reading!(api, actor, |db, _| work::not_anothers(db, actor, id).await)?;
    let changed = changing!(api, actor, "edited", |db, _| tasks::move_task(db, actor, id, &place)
        .await)?;
    reading!(api, actor, |_db, clock| Ok(written(
        &changed.task,
        clock,
        !changed.same
    )))
}

pub async fn set_personal_plan(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["day"])?;
    if !args.contains_key("day") {
        return Err(invalid("day", "is required (null removes the personal selection)"));
    }
    let day = text(args, "day")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    tasks::set_personal_plan(db, actor, id, day.as_deref()).await?;
    agents::did(db, actor, "planned", None, Some(id)).await?;
    api.hub.send_users(
        &api.hub.lock(),
        std::slice::from_ref(&actor.user_id),
        &json!({"t":"team_plan_changed","task_id":id,"day":day}),
    );
    Ok(json!({"task_id":id,"day":day}))
}
pub async fn invite_list(api: &Api, actor: &Actor) -> Result<Value> {
    agents::not_limited(actor)?;
    reading!(api, actor, |db, _| Ok(
        json!({"invites": tasks::space_invites(db, actor).await?})
    ))
}

pub async fn board_invite(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    agents::not_limited(actor)?;
    only(args, &["list_id", "person_id", "email", "role"])?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    if let Some(person) = tasks::board_invite(
        db,
        actor,
        &required(args, "list_id")?,
        text(args, "person_id")?.as_deref(),
        text(args, "email")?.as_deref(),
        &required(args, "role")?,
    )
    .await?
    {
        api.hub
            .send_users(&api.hub.lock(), &[person], &json!({"t":"team_invites_changed"}));
    }
    if let Some(email) = text(args, "email")? {
        api.hub
            .mail_board_invite(db, actor, &required(args, "list_id")?, &email, &required(args, "role")?)
            .await?;
    }
    Ok(json!({"status":"processed"}))
}

pub async fn invite_create(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    agents::not_limited(actor)?;
    only(args, &["space_id", "person_id", "role"])?;
    let space = required(args, "space_id")?;
    let person = required(args, "person_id")?;
    let role = required(args, "role")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let invite = tasks::create_space_invite(db, actor, &space, &person, &role).await?;
    api.hub
        .send_users(&api.hub.lock(), &[person], &json!({"t":"team_invites_changed"}));
    Ok(invite)
}

pub async fn invite_accept(api: &Api, actor: &Actor, invite: &str) -> Result<Value> {
    agents::not_limited(actor)?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let (space, joined) = tasks::accept_space_invite(db, actor, invite).await?;
    if joined {
        api.hub.member_put(db, &space, &actor.user_id, true).await;
    }
    api.hub.send_users(
        &api.hub.lock(),
        std::slice::from_ref(&actor.user_id),
        &json!({"t":"team_invites_changed"}),
    );
    Ok(json!({"space_id":space,"joined":joined}))
}

pub async fn invite_revoke(api: &Api, actor: &Actor, invite: &str) -> Result<Value> {
    agents::not_limited(actor)?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    tasks::revoke_space_invite(db, actor, invite).await?;
    Ok(json!({}))
}
pub async fn list_comments(api: &Api, actor: &Actor, id: &str) -> Result<Value> {
    reading!(api, actor, |db, _| {
        tasks::get_task(db, actor, id).await?;
        let comments = tasks::comments_of(db, &actor.user_id, id)
            .await?
            .ok_or(tasks::Error::NotFound("task"))?;
        Ok(json!({"task_id": id, "comments": comments}))
    })
}

pub async fn add_comment(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    if !actor.write {
        return Err(tasks::Error::Scope);
    }
    only(args, &["text"])?;
    let text = required(args, "text")?;
    if text.trim().is_empty() || text.chars().count() > tasks::COMMENT_MAX {
        return Err(invalid("text", "comment text is empty or too long"));
    }
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let seen = tasks::get_task(db, actor, id).await?;
    if agents::is_integration(&actor.eyes) {
        tasks::write_board(db, actor, &seen.list_id).await?;
    }
    let put = json!({"id": crate::random::id(), "task_id": id, "text": text});
    let Some((comment, space)) = tasks::comment_put(db, &actor.user_id, put.as_object().unwrap()).await? else {
        // A task the caller sees but only views is forbidden; one they do not see stays not found.
        return Err(match tasks::comments_of(db, &actor.user_id, id).await? {
            Some(_) => tasks::Error::Forbidden("you only view this task's space".into()),
            None => tasks::Error::NotFound("task"),
        });
    };
    api.hub
        .send_space(db, &space, &json!({"t": "comment", "op": "put", "comment": comment}))
        .await;
    agents::did(db, actor, "commented", Some(&seen.list_id), Some(id)).await?;
    Ok(comment)
}
pub const QUERY_FIELDS: [&str; 20] = [
    "column_id",
    "list_id",
    "space_id",
    "status",
    "due_from",
    "due_to",
    "done_from",
    "done_to",
    "my_day",
    "query",
    "tag",
    "pinned",
    "assignee",
    "sort",
    "limit",
    "cursor",
    "overdue",
    "priority",
    "agent",
    "blocked",
];

pub fn query_of(args: &Object) -> Result<Query> {
    only(args, &QUERY_FIELDS)?;
    let limit = integer(args, "limit")?;
    Ok(Query {
        column_id: text(args, "column_id")?,
        list_id: text(args, "list_id")?,
        space_id: text(args, "space_id")?,
        status: text(args, "status")?,
        due_from: text(args, "due_from")?,
        due_to: text(args, "due_to")?,
        done_from: text(args, "done_from")?,
        done_to: text(args, "done_to")?,
        my_day: text(args, "my_day")?,
        text: text(args, "query")?,
        tag: text(args, "tag")?,
        pinned: match args.get("pinned") {
            Some(Value::String(text)) if text == "true" => Some(true),
            Some(Value::String(text)) if text == "false" => Some(false),
            _ => boolean(args, "pinned")?,
        },
        assignee: text(args, "assignee")?,
        among: None,
        sort: text(args, "sort")?,
        limit: match limit {
            Some(limit) if limit < 1 => return Err(invalid("limit", format!("from 1 to {}", tasks::PAGE_MAX))),
            limit => limit.map(|limit| limit as usize),
        },
        cursor: text(args, "cursor")?,
    })
}

/// A yes or no that a REST address gives as text.
fn yes(args: &Object, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        Some(Value::String(text)) if text == "true" => Ok(Some(true)),
        Some(Value::String(text)) if text == "false" => Ok(Some(false)),
        _ => boolean(args, key),
    }
}

/// The tasks `args` (`QUERY_FIELDS`) ask for, each with the work on it.
pub async fn list_tasks(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    let mut query = query_of(args)?;
    reading!(api, actor, |db, clock| {
        if yes(args, "overdue")? == Some(true) {
            if query.due_to.is_some() || query.status.as_deref().is_some_and(|status| status != "open") {
                return Err(invalid(
                    "overdue",
                    "overdue tasks are open ones, due before today: leave out due_to",
                ));
            }
            query.due_to = clock.today().yesterday().ok().map(|day| day.to_string());
        }
        let work = work::of(db, &actor.eyes, None).await?;
        let wanted = args.get("priority").map(work::priority_of).transpose()?;
        let (agent, blocked) = (text(args, "agent")?, yes(args, "blocked")?);
        // Which tasks the work on them picks: those in `ids`, or, for what a task without any has too, all but those.
        let mut among: Option<(bool, std::collections::HashSet<String>)> = None;
        let mut pick = |keeps_bare: bool, keep: &dyn Fn(&work::Work) -> bool| {
            let ids = work
                .iter()
                .filter(|(_, work)| keep(work) != keeps_bare)
                .map(|(id, _)| id.clone());
            let next: (bool, std::collections::HashSet<String>) = (!keeps_bare, ids.collect());
            among = Some(match among.take() {
                None => next,
                Some((true, a)) if next.0 => (true, a.intersection(&next.1).cloned().collect()),
                Some((true, a)) => (true, a.difference(&next.1).cloned().collect()),
                Some((false, a)) if next.0 => (true, next.1.difference(&a).cloned().collect()),
                Some((false, a)) => (false, a.union(&next.1).cloned().collect()),
            });
        };
        if let Some(priority) = wanted {
            pick(priority.is_none(), &|work| work.priority == priority);
        }
        if let Some(blocked) = blocked {
            pick(!blocked, &|work| work.blocked.is_some() == blocked);
        }
        if let Some(agent) = &agent {
            let id = match agent.as_str() {
                "me" => agents::id_of(actor).ok_or_else(|| invalid("agent", "'me' is for agents"))?,
                id => id,
            };
            match id {
                "none" => pick(true, &|work| work.holder().is_none()),
                id => pick(false, &|work| work.holder().is_some_and(|(holder, _)| holder == id)),
            }
        }
        query.among = among;
        let page = tasks::list_tasks(db, actor, clock, &query).await?;
        Ok(json!({
            "tasks": page.tasks.iter().map(|task| with_work(task.api(clock), work.get(&task.id))).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor,
        }))
    })
}

fn with_work(mut task: Value, work: Option<&work::Work>) -> Value {
    task["work"] = work.map_or_else(|| work::Work::default().wire(), work::Work::wire);
    task
}

/// A task with everything of the work on it: its links and test reports too.
pub async fn get_task(api: &Api, actor: &Actor, id: &str) -> Result<(Value, i64)> {
    reading!(api, actor, |db, clock| {
        let mut task = tasks::get_task(db, actor, id).await?;
        task.space_id = visible_space(db, actor, &task.list_id).await?;
        let work = work::of(db, &actor.eyes, Some(id)).await?;
        let mut value = with_work(task.api(clock), work.get(id));
        let (links, reports) = work::evidence(db, id).await?;
        value["work"]["links"] = json!(links);
        value["work"]["reports"] = json!(reports);
        Ok((value, task.version))
    })
}

/// The work on a task changed: it is written down, the devices hear of it, and the task goes back.
async fn worked(api: &Api, actor: &Actor, action: &str, task: &tasks::Task) -> Result<Value> {
    {
        let mut db = api.hub.db().await?;
        let db = &mut db;
        agents::did(db, actor, action, Some(&task.list_id), Some(&task.id)).await?;
        api.hub
            .send_space(db, &task.space_id, &json!({"t": "task_work", "task_id": task.id}))
            .await;
    }
    Ok(get_task(api, actor, &task.id).await?.0)
}

pub async fn set_details(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["priority", "acceptance", "agent_id"])?;
    let task = reading!(api, actor, |db, _| work::set_details(db, actor, id, args).await)?;
    worked(api, actor, "details_changed", &task).await
}

/// An agent takes a task, which then goes to the board's `In Progress` column if it has one.
pub async fn claim_task(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["lease_minutes"])?;
    let minutes = integer(args, "lease_minutes")?;
    let task = reading!(api, actor, |db, _| work::claim(db, actor, id, minutes).await)?;
    move_to(api, actor, &task, "in_progress", false).await?;
    worked(api, actor, "claimed", &task).await
}

pub async fn release_task(api: &Api, actor: &Actor, id: &str) -> Result<Value> {
    let task = reading!(api, actor, |db, _| work::release(db, actor, id).await)?;
    worked(api, actor, "released", &task).await
}

/// Moves a task to the column that stands for `status`; without one it is an error only if `needed`.
async fn move_to(api: &Api, actor: &Actor, task: &tasks::Task, status: &str, needed: bool) -> Result<()> {
    let list = reading!(api, actor, |db, _| Ok::<_, Error>(
        tasks::lists_of(db, &actor.eyes)
            .await?
            .into_iter()
            .find(|list| list.id == task.list_id)
            .ok_or(Error::NotFound("list"))?
    ))?;
    let Some(column) = work::column_for(&list.columns, status) else {
        if !needed {
            return Ok(());
        }
        let names: Vec<&str> = list.columns.iter().map(|column| column.name.as_str()).collect();
        return Err(invalid(
            "status",
            format!("this board has no column for it; its columns: {}", names.join(", ")),
        ));
    };
    if task.column_id.as_deref() == Some(column.as_str()) {
        return Ok(());
    }
    let patch = Patch {
        column_id: Change::Set(column),
        ..Patch::default()
    };
    changing!(api, actor, "moved", |db, clock| {
        tasks::update_task(db, actor, clock, &task.id, &patch, None).await
    })?;
    Ok(())
}

/// A task's place in the flow of work: its board column, and done or open with it. `blocked` needs a reason.
pub async fn set_status(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["status", "reason"])?;
    let status = required(args, "status")?;
    if !work::STATUSES.contains(&status.as_str()) {
        return Err(invalid("status", work::STATUSES.join(", ")));
    }
    let reason = text(args, "reason")?.map(|reason| reason.trim().to_string());
    let reason = reason.filter(|reason| !reason.is_empty());
    if status == "blocked" && reason.is_none() {
        return Err(invalid("reason", "say what blocks it"));
    }
    if reason
        .as_ref()
        .is_some_and(|reason| reason.chars().count() > work::TEXT_MAX)
    {
        return Err(invalid("reason", format!("at most {} characters", work::TEXT_MAX)));
    }
    let task = reading!(api, actor, |db, _| {
        work::not_anothers(db, actor, id).await?;
        work::changeable(db, actor, id).await
    })?;
    // A board may have no column for these two: being blocked or done is known without one.
    move_to(
        api,
        actor,
        &task,
        &status,
        !matches!(status.as_str(), "blocked" | "done"),
    )
    .await?;
    if task.done != (status == "done") {
        changing!(
            api,
            actor,
            if status == "done" { "completed" } else { "reopened" },
            |db, _| tasks::set_done(db, actor, id, status == "done").await
        )?;
    }
    reading!(api, actor, |db, _| {
        work::set_blocked(db, id, reason.as_deref().filter(|_| status == "blocked")).await
    })?;
    worked(api, actor, &format!("status_{status}"), &task).await
}

pub async fn add_link(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["kind", "url", "title"])?;
    let (kind, url) = (required(args, "kind")?, required(args, "url")?);
    let title = text(args, "title")?.unwrap_or_default();
    let task = reading!(api, actor, |db, _| work::add_link(db, actor, id, &kind, &url, &title)
        .await)?;
    worked(api, actor, "link_added", &task).await
}

pub async fn add_report(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["outcome", "summary"])?;
    let (outcome, summary) = (required(args, "outcome")?, required(args, "summary")?);
    let task = reading!(api, actor, |db, _| work::add_report(db, actor, id, &outcome, &summary)
        .await)?;
    worked(api, actor, "tests_reported", &task).await
}

pub async fn list_agents(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, actor, |db, _| work::agents(db, actor).await)
}

pub async fn task_history(api: &Api, actor: &Actor, id: &str) -> Result<Value> {
    reading!(api, actor, |db, _| agents::history(db, actor, id).await)
}

pub async fn statistics(api: &Api, actor: &Actor, space: &str) -> Result<Value> {
    reading!(api, actor, |db, clock| work::statistics(db, actor, clock, space).await)
}

pub const CREATE_FIELDS: [&str; 14] = [
    "title",
    "note",
    "list_id",
    "list_name",
    "due_date",
    "due_time",
    "my_day",
    "reminder_at",
    "reminder_repeat",
    "pinned",
    "tags",
    "subtasks",
    "assignee_ids",
    "column_id",
];

/// A new task: its answer, and whether it is an earlier one given back (the same request again).
pub async fn create_task(api: &Api, actor: &Actor, args: &Object, key: Option<&str>) -> Result<(Value, bool)> {
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let clock = &tasks::clock_of(db, &api.hub.config.clock, &actor.user_id).await?;
    let new = new_task(db, actor, args).await?;
    let mut created = tasks::create_task(db, actor, clock, &new, key).await?;
    if !created.replayed {
        let (list, id) = (created.task.list_id.clone(), created.task.id.clone());
        agents::did(db, actor, "created", Some(&list), Some(&id)).await?;
        api.hub
            .task_changed(db, &tasks::Changed::of(None, created.task.clone(), &actor.user_id))
            .await;
    }
    created.task.space_id = visible_space(db, actor, &created.task.list_id).await?;
    Ok((written(&created.task, clock, !created.replayed), created.replayed))
}

pub(super) async fn new_task(db: &mut Db, actor: &Actor, args: &Object) -> Result<NewTask> {
    only(args, &[&CREATE_FIELDS[..], &["request_id"]].concat())?;
    let list_name = text(args, "list_name")?;
    let list_id = match (text(args, "list_id")?, list_name) {
        (Some(_), Some(_)) => return Err(invalid("list_name", "give list_id or list_name, not both")),
        (Some(id), None) => Some(id),
        (None, Some(name)) => Some(tasks::list_named(db, actor, &name).await?.id),
        (None, None) => None,
    };
    let new = NewTask {
        title: required(args, "title")?,
        note: text(args, "note")?,
        list_id,
        due_date: text(args, "due_date")?,
        due_time: text(args, "due_time")?,
        my_day: text(args, "my_day")?,
        reminder_at: text(args, "reminder_at")?,
        reminder_repeat: text(args, "reminder_repeat")?,
        pinned: boolean(args, "pinned")?.unwrap_or(false),
        tags: args.get("tags").cloned(),
        subtasks: args.get("subtasks").cloned(),
        assignees: args.get("assignee_ids").cloned(),
        column_id: text(args, "column_id")?,
    };
    Ok(new)
}

/// What a change gives back: the task's id, whether anything changed, and the task as it is now.
pub(super) fn written(task: &tasks::Task, clock: &Clock, changed: bool) -> Value {
    json!({"task_id": task.id, "changed": changed, "version": task.version, "task": task.api(clock)})
}

pub const UPDATE_FIELDS: [&str; 13] = [
    "title",
    "note",
    "list_id",
    "due_date",
    "due_time",
    "my_day",
    "reminder_at",
    "reminder_repeat",
    "pinned",
    "tags",
    "subtasks",
    "assignee_ids",
    "column_id",
];

pub fn patch_of(args: &Object, extra: &[&str]) -> Result<Patch> {
    only(args, &[&UPDATE_FIELDS[..], extra].concat())?;
    let title = match args.get("title") {
        Some(Value::Null) => return Err(invalid("title", "a task keeps a title")),
        _ => text(args, "title")?,
    };
    let list_id = match args.get("list_id") {
        Some(Value::Null) => return Err(invalid("list_id", "a task stays in a list")),
        _ => text(args, "list_id")?,
    };
    Ok(Patch {
        title,
        note: Change::of(args, "note")?,
        list_id,
        due_date: Change::of(args, "due_date")?,
        due_time: Change::of(args, "due_time")?,
        my_day: Change::of(args, "my_day")?,
        reminder_at: Change::of(args, "reminder_at")?,
        reminder_repeat: Change::of(args, "reminder_repeat")?,
        pinned: boolean(args, "pinned")?,
        tags: args.get("tags").cloned(),
        subtasks: args.get("subtasks").cloned(),
        assignees: args.get("assignee_ids").cloned(),
        column_id: Change::of(args, "column_id")?,
    })
}

pub async fn update_task(api: &Api, actor: &Actor, id: &str, patch: &Patch, version: Option<i64>) -> Result<Value> {
    if patch.list_id.is_some() || !matches!(patch.column_id, Change::Keep) {
        reading!(api, actor, |db, _| work::not_anothers(db, actor, id).await)?;
    }
    let changed = changing!(api, actor, "edited", |db, clock| {
        tasks::update_task(db, actor, clock, id, patch, version).await
    })?;
    reading!(api, actor, |_db, clock| Ok(written(
        &changed.task,
        clock,
        !changed.same
    )))
}

pub async fn set_done(api: &Api, actor: &Actor, id: &str, done: bool) -> Result<Value> {
    reading!(api, actor, |db, _| work::not_anothers(db, actor, id).await)?;
    let action = if done { "completed" } else { "reopened" };
    let changed = changing!(api, actor, action, |db, _| tasks::set_done(db, actor, id, done).await)?;
    reading!(api, actor, |_db, clock| Ok(written(
        &changed.task,
        clock,
        !changed.same
    )))
}

/// Deletes a task for everyone who sees it.
pub async fn delete_task(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let list = tasks::get_task(db, actor, id).await?.list_id;
    work::not_anothers(db, actor, id).await?;
    if !api.may_delete(actor) {
        return Err(Error::Forbidden(
            "this integration deleted many tasks within the hour: the rest is for the person to delete".into(),
        ));
    }
    let (space, updated) = tasks::delete_task(db, actor, id).await?;
    api.hub.task_deleted(db, &space, id, updated).await;
    agents::did(db, actor, "deleted", Some(&list), Some(id)).await?;
    Ok(())
}

pub async fn set_my_day(api: &Api, actor: &Actor, id: &str, date: Option<&str>) -> Result<Value> {
    let changed = changing!(api, actor, "planned", |db, clock| tasks::set_my_day(
        db, actor, clock, id, date
    )
    .await)?;
    reading!(api, actor, |_db, clock| Ok(written(
        &changed.task,
        clock,
        !changed.same
    )))
}

pub async fn set_reminder(
    api: &Api,
    actor: &Actor,
    id: &str,
    at: Option<&str>,
    repeat: &Change<String>,
) -> Result<Value> {
    let changed = changing!(api, actor, "reminder_set", |db, clock| {
        tasks::set_reminder(db, actor, clock, id, at, repeat).await
    })?;
    reading!(api, actor, |_db, clock| Ok(written(
        &changed.task,
        clock,
        !changed.same
    )))
}

/// The caller and what it may do.
pub async fn me(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, actor, |db, clock| {
        let spaces: Vec<Value> = tasks::spaces(db, &actor.eyes)
            .await?
            .into_iter()
            .map(|(id, name, role)| json!({"id": id, "name": name, "role": role.name()}))
            .collect();
        let scopes = if actor.write {
            vec![tasks::READ, tasks::WRITE]
        } else {
            vec![tasks::READ]
        };
        Ok(json!({
            "user": {"id": actor.user_id, "name": tasks::user_name(db, &actor.user_id).await?,
                     "email": if actor.limited { Value::Null } else { tasks::me_wire(db, &actor.user_id).await?["email"].clone() }},
            "integration_id": agents::id_of(actor),
            "scopes": scopes,
            "calendars": match crate::calendar::reach(db, actor).await? {
                (false, _) => "off",
                (true, write) => if write { "write" } else { "read" },
            },
            "approval_needed": actor.approval,
            "spaces": spaces,
            "time_zone_from": tasks::person_zone(db, clock, &actor.user_id).await?.1,
            "today": today(clock),
        }))
    })
}

/// The caller changes their own name or e-mail (`PATCH /api/v1/me`; an e-mail of `""` removes it): `me` as it is
/// now. Their devices hear of it.
pub async fn update_me(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    agents::not_limited(actor)?;
    if api.hub.is_cloud() {
        return update_me_cloud(api, actor, args).await;
    }
    only(args, &["name", "email", "time_zone"])?;
    if !actor.write {
        return Err(Error::Scope);
    }
    choose_zone(api, actor, args).await?;
    let (name, email) = (text(args, "name")?, text(args, "email")?);
    {
        let mut db = api.hub.db().await?;
        let db = &mut db;
        tasks::set_profile(db, &actor.user_id, name.as_deref(), email.as_deref()).await?;
        api.hub.profile_changed(db, &actor.user_id).await;
    }
    me(api, actor).await
}

/// A notification's title and text are at most this long.
const NOTE_TITLE_MAX: usize = 200;
const NOTE_TEXT_MAX: usize = 1000;

/// A notification to devices that are connected now, shown as a phone's is: those of the caller's own person, and of
/// the people that person chose for the integration (`agents::told`). It says who sent it (the integration's name, which
/// the caller cannot choose) and, with `list_id`, about which board. Nothing of it is kept but that it was sent.
pub async fn notify(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["title", "text", "list_id", "person_ids"])?;
    let title = crate::py::clean(&required(args, "title")?, NOTE_TITLE_MAX);
    if title.is_empty() {
        return Err(invalid("title", "a title is needed"));
    }
    let body = crate::py::clean(&text(args, "text")?.unwrap_or_default(), NOTE_TEXT_MAX);
    let list = text(args, "list_id")?;
    // Only these of the people it may tell; whoever else is named here is left out, as `people` in the answer shows.
    let wanted: Option<Vec<&str>> = match args.get("person_ids") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_array()
                .filter(|ids| ids.len() <= agents::GRANTS_MAX)
                .and_then(|ids| ids.iter().map(Value::as_str).collect())
                .ok_or_else(|| {
                    invalid(
                        "person_ids",
                        format!("a list of at most {} people's ids", agents::GRANTS_MAX),
                    )
                })?,
        ),
    };
    let is_wanted = |person: &str| wanted.as_ref().is_none_or(|ids| ids.contains(&person));
    let mut db = api.hub.db().await?;
    let id = agents::id_of(actor);
    let (app, person, own) = match id {
        None => ("Ondaero".to_string(), String::new(), true),
        Some(id) => agents::notifies_as(&mut db, id).await?.ok_or_else(|| {
            Error::Forbidden("this integration may not send notifications: allow it in Ondaero's settings".into())
        })?,
    };
    let mut board = None;
    if let Some(list) = &list {
        board = db
            .query_row(
                &format!(
                    "SELECT l.name FROM lists l JOIN {} a ON a.list_id = l.id \
                     WHERE l.id = ? AND a.user_id = ? AND l.deleted = 0",
                    agents::lists_view(&actor.eyes)
                ),
                [list.as_str(), actor.eyes.as_str()],
                |row| row.get(0),
            )
            .await
            .optional()?;
        if let (None, Some(id)) = (&board, id) {
            board = agents::told_board(&mut db, id, list).await?;
        }
        if board.is_none() {
            return Err(Error::NotFound("list"));
        }
    }
    let own = own && is_wanted(&actor.user_id);
    let mut others = match id {
        Some(id) => agents::told(&mut db, id, list.as_deref()).await?,
        None => Vec::new(),
    };
    others.retain(|person| is_wanted(person));
    let note = |app: String| {
        json!({"t": "event", "from": "hub", "kind": "note", "data": {
            "app": app, "title": title, "text": body, "code": "api", "args": {"list_id": list},
        }})
    };
    // Others may not know whose "Deploy" it is: without a board to say so, its person's name does.
    let theirs = note(format!("{app} · {}", board.as_deref().unwrap_or(&person)));
    let mine = note(board.map_or(app.clone(), |board| format!("{app} · {board}")));
    let delivered = {
        let st = api.hub.lock();
        let own = match own {
            true => api.hub.send_users(&st, std::slice::from_ref(&actor.user_id), &mine),
            false => 0,
        };
        own + api.hub.send_users(&st, &others, &theirs)
    };
    let mut people = others;
    if own {
        people.insert(0, actor.user_id.clone());
    }
    // One that nobody's device was there for is not written down: its sender may try many times.
    if let (Some(id), true) = (id, delivered > 0) {
        agents::notified(&mut db, id, &actor.user_id, list.as_deref(), &people).await?;
    }
    Ok(json!({"delivered": delivered, "people": people.len()}))
}

/// A token for the caller's own person (`write` only if the caller itself writes).
/// At most this many working tokens per person.
const TOKENS_MAX: i64 = 50;

pub async fn create_token(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(
        args,
        &[
            "name",
            "scopes",
            "expires_in_days",
            "spaces",
            "calendar",
            "approval",
            "notify",
            "notify_people",
            "all_spaces",
            "create_spaces",
        ],
    )?;
    let Some(device) = actor.principal.strip_prefix("device:") else {
        return Err(Error::Forbidden(
            "tokens are made from a device or with `ondaero-hub token add`".into(),
        ));
    };
    let write = match args.get("scopes") {
        None | Some(Value::Null) => false,
        Some(Value::Array(scopes)) => {
            let mut write = false;
            for scope in scopes {
                match scope.as_str() {
                    Some(tasks::READ) => {}
                    Some(tasks::WRITE) => write = true,
                    _ => return Err(invalid("scopes", "tasks:read and tasks:write")),
                }
            }
            write
        }
        Some(_) => return Err(invalid("scopes", "a list such as [\"tasks:read\"]")),
    };
    let expires = match integer(args, "expires_in_days")? {
        Some(days) if !(1..=3650).contains(&days) => return Err(invalid("expires_in_days", "from 1 to 3650")),
        days => days.map(|days| crate::store::now_ms() + days * 24 * 3600 * 1000),
    };
    let name = text(args, "name")?.unwrap_or_default();
    let mut db = api.hub.db().await?;
    let db = &mut db;
    // A cloud hub's new token sees only the spaces it is given. A person's own hub opens all to one made without a word
    // about spaces, as it always did.
    let said = ["spaces", "all_spaces", "create_spaces"]
        .iter()
        .any(|key| args.contains_key(*key));
    let mut grants = agents::grants_of(db, &actor.user_id, args).await?;
    let people = agents::people_of(db, &actor.user_id, args).await?;
    if !said && !api.hub.is_cloud() {
        (grants.all_spaces, grants.create_spaces) = (true, true);
    }
    // Made on this device, it stops working when the device is removed.
    let mut tx = db.begin().await?;
    tasks::lock_person(&mut tx, &actor.user_id).await?;
    if tasks::live_tokens(&mut tx, &actor.user_id).await? >= TOKENS_MAX {
        return Err(invalid(
            "tokens",
            format!("at most {TOKENS_MAX} working tokens: revoke one first"),
        ));
    }
    let (mut shown, token) = tasks::add_token(&mut tx, &actor.user_id, &name, write, expires, &grants).await?;
    if api.hub.is_cloud()
        && let Some(id) = shown["id"].as_str()
    {
        // Tokens from before could do all the person can; new ones never manage people or the account.
        agents::capped(&mut tx, id).await?;
    }
    if let (Some(people), Some(id)) = (&people, shown["id"].as_str()) {
        agents::write_people(&mut tx, id, people).await?;
    }
    tx.execute(
        "UPDATE api_tokens SET device_id = ? WHERE id = ?",
        [Some(device), shown["id"].as_str()],
    )
    .await?;
    tx.commit().await?;
    shown["token"] = json!(token);
    shown["grants"] = grants.wire();
    Ok(shown)
}

pub async fn tokens(api: &Api, actor: &Actor) -> Result<Value> {
    if let Some(id) = actor.principal.strip_prefix("token:").filter(|_| actor.limited) {
        // A token is told of itself, not of the person's others.
        let mut all = reading!(api, actor, |db, _| tasks::tokens(db, Some(&actor.user_id)).await)?;
        all.retain(|token| token["id"] == id);
        return Ok(json!({"tokens": all}));
    }
    reading!(api, actor, |db, _| {
        Ok(json!({"tokens": tasks::tokens(db, Some(&actor.user_id)).await?}))
    })
}

pub async fn revoke_token(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    // A token may end itself, never the person's others: those are the devices' to revoke.
    let own = actor.principal.strip_prefix("token:") == Some(id);
    if !own && !actor.principal.starts_with("device:") {
        return Err(Error::Forbidden("other tokens are revoked from a device".into()));
    }
    reading!(api, actor, |db, _| {
        if tasks::revoke_token(db, Some(&actor.user_id), id).await? {
            Ok(())
        } else {
            Err(Error::NotFound("token"))
        }
    })
}

/// `time_zone` of `PATCH /api/v1/me`: an IANA name, or null to follow the devices again.
async fn choose_zone(api: &Api, actor: &Actor, args: &Object) -> Result<()> {
    if !args.contains_key("time_zone") {
        return Ok(());
    }
    let zone = text(args, "time_zone")?;
    tasks::choose_time_zone(&mut api.hub.db().await?, &actor.user_id, zone.as_deref()).await
}

/// `PATCH /api/v1/me` on a cloud hub: the name as anywhere; a new `email` gets a code by mail first (`pending:
/// "email"`), which `email_code` then confirms (`Hub::email_change`).
async fn update_me_cloud(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "email", "email_code", "time_zone"])?;
    if agents::id_of(actor).is_some() && (args.contains_key("email") || args.contains_key("email_code")) {
        return Err(Error::Forbidden(
            "the address one signs in with is changed in an Ondaero app".into(),
        ));
    }
    if !actor.write {
        return Err(Error::Scope);
    }
    choose_zone(api, actor, args).await?;
    let (name, email, code) = (text(args, "name")?, text(args, "email")?, text(args, "email_code")?);
    let change = {
        let mut db = api.hub.db().await?;
        let db = &mut db;
        let change = api
            .hub
            .email_change(db, &actor.user_id, email.as_deref(), code.as_deref())
            .await?;
        tasks::set_profile(db, &actor.user_id, name.as_deref(), None).await?;
        api.hub.profile_changed(db, &actor.user_id).await;
        change
    };
    let mut me = me(api, actor).await?;
    if change == crate::hub::EmailChange::Pending {
        me["pending"] = json!("email");
    }
    Ok(me)
}

/// `GET /api/v1/me/export` (a cloud hub, a device's token): everything the caller can read (`tasks::export`).
pub async fn export(api: &Api, actor: &Actor) -> Result<Value> {
    if !actor.principal.starts_with("device:") {
        return Err(Error::Scope);
    }
    let mut out = reading!(api, actor, |db, clock| tasks::export(db, actor, clock).await)?;
    out["calendar"] = super::calendar::export(api, actor).await?;
    Ok(out)
}

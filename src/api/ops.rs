// SPDX-License-Identifier: GPL-3.0-or-later
//! The operations REST and MCP share: each reads its arguments from a JSON object, checks them, runs the `tasks`
//! function under the hub's lock and, for a change, tells the devices. A REST body and an MCP tool's arguments
//! use the same names.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::Api;
use crate::py::Object;
use crate::tasks::{self, Actor, Change, Changed, Clock, Error, NewTask, Patch, Query, Result, invalid};

/// Reads under the hub's lock.
fn reading<T>(api: &Api, work: impl FnOnce(&Connection, &Clock) -> Result<T>) -> Result<T> {
    let st = api.hub.lock();
    work(st.store.connection(), &api.hub.config.clock)
}

/// A change under the hub's lock; the devices of the task's space hear of it before the lock goes.
fn visible_space(db: &Connection, actor: &Actor, list: &str) -> Result<String> {
    Ok(db.query_row(
        "SELECT space_id FROM list_access WHERE list_id=? AND user_id=?",
        [list, &actor.user_id],
        |row| row.get(0),
    )?)
}

fn changing(api: &Api, actor: &Actor, work: impl FnOnce(&Connection, &Clock) -> Result<Changed>) -> Result<Changed> {
    let mut st = api.hub.lock();
    let mut changed = match work(st.store.connection(), &api.hub.config.clock) {
        Err(Error::Conflict(mut task)) => {
            task.space_id = visible_space(st.store.connection(), actor, &task.list_id)?;
            return Err(Error::Conflict(task));
        }
        result => result?,
    };
    if !changed.same {
        api.hub.task_changed(&mut st, &changed);
    }
    changed.task.space_id = visible_space(st.store.connection(), actor, &changed.task.list_id)?;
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

/// The lists the caller sees, with today's date in the hub's time zone.
pub fn lists(api: &Api, actor: &Actor) -> Result<Value> {
    reading(api, |db, clock| {
        Ok(
            json!({"lists": tasks::list_lists(db, actor)?, "layouts":tasks::list_layouts(db, &actor.user_id)?, "today": today(clock)}),
        )
    })
}

pub fn create_list(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "space_id"])?;
    let name = required(args, "name")?;
    let space = text(args, "space_id")?;
    let st = api.hub.lock();
    let list = tasks::create_list(st.store.connection(), actor, &name, space.as_deref())?;
    api.hub.list_changed(&st, &list);
    Ok(json!({"id": list.id, "name": list.name, "space_id": list.space_id}))
}

/// Renames a list or gives it new columns (`columns` replaces them all); the tasks of a column that is gone move to
/// the first one left. The space's devices hear of those tasks and then of the list.
pub fn update_list(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["name", "columns"])?;
    let name = match args.get("name") {
        Some(Value::Null) => return Err(invalid("name", "a list keeps a name")),
        _ => text(args, "name")?,
    };
    let st = api.hub.lock();
    let changed = tasks::update_list(st.store.connection(), actor, id, name.as_deref(), args.get("columns"))?;
    api.hub.list_put(&st, &changed);
    let list = &changed.list;
    Ok(
        json!({"id": list.id, "name": list.name, "space_id": visible_space(st.store.connection(),actor,&list.id)?, "columns": list.columns_wire()}),
    )
}

/// Deletes a list and its tasks; nothing to do (already gone, or not the caller's to see) is fine too.
pub fn delete_list(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    let mut st = api.hub.lock();
    if let Some(gone) = tasks::delete_list(st.store.connection(), actor, id, crate::store::now_ms())? {
        api.hub.list_deleted(&mut st, &gone);
    }
    Ok(())
}

/// Everyone on this hub (on a cloud hub, everyone the caller knows), to put in a space.
pub fn people(api: &Api, actor: &Actor) -> Result<Value> {
    if api.hub.is_cloud() {
        // A cloud hub: only the caller and the people they share a space with.
        return reading(api, |db, _| {
            Ok(json!({"people": tasks::people_of(db, &actor.user_id)?}))
        });
    }
    reading(api, |db, _| Ok(json!({"people": tasks::people(db)?})))
}

/// The caller's spaces and their people.
pub fn spaces(api: &Api, actor: &Actor) -> Result<Value> {
    reading(api, |db, _| tasks::team_of(db, &actor.user_id))
}

/// How a team is doing (`team::overview`), over the last `days` days.
pub fn team_overview(api: &Api, actor: &Actor, space: &str, args: &Object) -> Result<Value> {
    only(args, &["days"])?;
    let days = integer(args, "days")?;
    reading(api, |db, clock| super::team::overview(db, actor, clock, space, days))
}

pub fn create_space(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    create_space_once(api, actor, args, None).map(|(value, _)| value)
}

pub fn create_space_once(api: &Api, actor: &Actor, args: &Object, key: Option<&str>) -> Result<(Value, bool)> {
    only(args, &["name"])?;
    let name = required(args, "name")?;
    let st = api.hub.lock();
    let (space, list, replayed) = tasks::create_space_once(st.store.connection(), actor, &name, key)?;
    if !replayed {
        api.hub.member_put(&st, &space, &actor.user_id, true);
    }
    Ok((
        json!({"id":space,"name":crate::py::clean(&name,tasks::LIST_NAME_MAX),"list":{"id":list.id,"name":list.name}}),
        replayed,
    ))
}

pub fn set_member(api: &Api, actor: &Actor, space: &str, person: &str, args: &Object) -> Result<Value> {
    only(args, &["role"])?;
    let role = required(args, "role")?;
    let st = api.hub.lock();
    let db = st.store.connection();
    let new = if api.hub.is_cloud() || space.starts_with("board:") {
        tasks::change_role(db, actor, space, person, &role)?;
        false
    } else {
        tasks::set_member(db, actor, space, person, &role)?
    };
    api.hub.member_put(&st, space, person, new);
    Ok(tasks::member_wire(db, space, person)?.unwrap_or_default())
}

pub fn remove_member(api: &Api, actor: &Actor, space: &str, person: &str) -> Result<()> {
    let mut st = api.hub.lock();
    let changed = tasks::remove_member(st.store.connection(), actor, space, person)?;
    api.hub.member_removed(&mut st, space, person, &changed);
    Ok(())
}

pub fn list_personal_plan(api: &Api, actor: &Actor) -> Result<Value> {
    reading(api, |db, clock| {
        let tasks: Vec<Value> = tasks::personal_plan(db, actor)?
            .into_iter()
            .map(|(task_id, day)| json!({"task_id":task_id,"day":day}))
            .collect();
        Ok(json!({"tasks":tasks,"today":today(clock)}))
    })
}

pub fn set_layout(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["layout"])?;
    let layout = text(args, "layout")?.ok_or_else(|| invalid("layout", "required"))?;
    let st = api.hub.lock();
    let event = tasks::set_layout(st.store.connection(), actor, id, &layout)?;
    api.hub.send_users(&st, std::slice::from_ref(&actor.user_id), &event);
    Ok(event)
}

pub fn set_personal_plan(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["day"])?;
    if !args.contains_key("day") {
        return Err(invalid("day", "is required (null removes the personal selection)"));
    }
    let day = text(args, "day")?;
    let st = api.hub.lock();
    tasks::set_personal_plan(st.store.connection(), actor, id, day.as_deref())?;
    api.hub.send_users(
        &st,
        std::slice::from_ref(&actor.user_id),
        &json!({"t":"team_plan_changed","task_id":id,"day":day}),
    );
    Ok(json!({"task_id":id,"day":day}))
}
pub fn invite_list(api: &Api, actor: &Actor) -> Result<Value> {
    reading(api, |db, _| Ok(json!({"invites": tasks::space_invites(db, actor)?})))
}

pub fn board_invite(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["list_id", "person_id", "email", "role"])?;
    let st = api.hub.lock();
    if let Some(person) = tasks::board_invite(
        st.store.connection(),
        actor,
        &required(args, "list_id")?,
        text(args, "person_id")?.as_deref(),
        text(args, "email")?.as_deref(),
        &required(args, "role")?,
    )? {
        api.hub.send_users(&st, &[person], &json!({"t":"team_invites_changed"}));
    }
    if let Some(email) = text(args, "email")? {
        api.hub.mail_board_invite(
            st.store.connection(),
            actor,
            &required(args, "list_id")?,
            &email,
            &required(args, "role")?,
        )?;
    }
    Ok(json!({"status":"processed"}))
}

pub fn invite_create(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["space_id", "person_id", "role"])?;
    let space = required(args, "space_id")?;
    let person = required(args, "person_id")?;
    let role = required(args, "role")?;
    let st = api.hub.lock();
    let invite = tasks::create_space_invite(st.store.connection(), actor, &space, &person, &role)?;
    api.hub.send_users(&st, &[person], &json!({"t":"team_invites_changed"}));
    Ok(invite)
}

pub fn invite_accept(api: &Api, actor: &Actor, invite: &str) -> Result<Value> {
    let st = api.hub.lock();
    let (space, joined) = tasks::accept_space_invite(st.store.connection(), actor, invite)?;
    if joined {
        api.hub.member_put(&st, &space, &actor.user_id, true);
    }
    api.hub.send_users(
        &st,
        std::slice::from_ref(&actor.user_id),
        &json!({"t":"team_invites_changed"}),
    );
    Ok(json!({"space_id":space,"joined":joined}))
}

pub fn invite_revoke(api: &Api, actor: &Actor, invite: &str) -> Result<Value> {
    let st = api.hub.lock();
    tasks::revoke_space_invite(st.store.connection(), actor, invite)?;
    Ok(json!({}))
}
pub fn list_comments(api: &Api, actor: &Actor, id: &str) -> Result<Value> {
    reading(api, |db, _| {
        let comments = tasks::comments_of(db, &actor.user_id, id)?.ok_or(tasks::Error::NotFound("task"))?;
        Ok(json!({"task_id": id, "comments": comments}))
    })
}

pub fn add_comment(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    if !actor.write {
        return Err(tasks::Error::Scope);
    }
    only(args, &["text"])?;
    let text = required(args, "text")?;
    if text.trim().is_empty() || text.chars().count() > tasks::COMMENT_MAX {
        return Err(invalid("text", "comment text is empty or too long"));
    }
    let st = api.hub.lock();
    let db = st.store.connection();
    let put = json!({"id": crate::random::id(), "task_id": id, "text": text});
    let Some((comment, space)) = tasks::comment_put(db, &actor.user_id, put.as_object().unwrap())? else {
        // A task the caller sees but only views is forbidden; one they do not see stays not found.
        return Err(match tasks::comments_of(db, &actor.user_id, id)? {
            Some(_) => tasks::Error::Forbidden("you only view this task's space".into()),
            None => tasks::Error::NotFound("task"),
        });
    };
    api.hub
        .send_space(&st, &space, &json!({"t": "comment", "op": "put", "comment": comment}));
    Ok(comment)
}
pub const QUERY_FIELDS: [&str; 15] = [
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
];

pub fn query_of(args: &Object) -> Result<Query> {
    only(args, &QUERY_FIELDS)?;
    let limit = integer(args, "limit")?;
    Ok(Query {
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
        sort: text(args, "sort")?,
        limit: match limit {
            Some(limit) if limit < 1 => return Err(invalid("limit", format!("from 1 to {}", tasks::PAGE_MAX))),
            limit => limit.map(|limit| limit as usize),
        },
        cursor: text(args, "cursor")?,
    })
}

pub fn list_tasks(api: &Api, actor: &Actor, query: &Query) -> Result<Value> {
    reading(api, |db, clock| {
        let page = tasks::list_tasks(db, actor, clock, query)?;
        Ok(json!({
            "tasks": page.tasks.iter().map(|task| task.api(clock)).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor,
        }))
    })
}

pub fn get_task(api: &Api, actor: &Actor, id: &str) -> Result<(Value, i64)> {
    reading(api, |db, clock| {
        let mut task = tasks::get_task(db, actor, id)?;
        task.space_id = visible_space(db, actor, &task.list_id)?;
        Ok((task.api(clock), task.version))
    })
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
pub fn create_task(api: &Api, actor: &Actor, args: &Object, key: Option<&str>) -> Result<(Value, bool)> {
    only(args, &[&CREATE_FIELDS[..], &["request_id"]].concat())?;
    let list_name = text(args, "list_name")?;
    let mut st = api.hub.lock();
    let clock = api.hub.config.clock.clone();
    let db = st.store.connection();
    let list_id = match (text(args, "list_id")?, list_name) {
        (Some(_), Some(_)) => return Err(invalid("list_name", "give list_id or list_name, not both")),
        (Some(id), None) => Some(id),
        (None, Some(name)) => Some(tasks::list_named(db, actor, &name)?.id),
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
    let mut created = tasks::create_task(db, actor, &clock, &new, key)?;
    if !created.replayed {
        api.hub
            .task_changed(&mut st, &tasks::Changed::of(None, created.task.clone(), &actor.user_id));
    }
    created.task.space_id = visible_space(st.store.connection(), actor, &created.task.list_id)?;
    Ok((written(&created.task, &clock, !created.replayed), created.replayed))
}

/// What a change gives back: the task's id, whether anything changed, and the task as it is now.
fn written(task: &tasks::Task, clock: &Clock, changed: bool) -> Value {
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

pub fn update_task(api: &Api, actor: &Actor, id: &str, patch: &Patch, version: Option<i64>) -> Result<Value> {
    let changed = changing(api, actor, |db, clock| {
        tasks::update_task(db, actor, clock, id, patch, version)
    })?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

pub fn set_done(api: &Api, actor: &Actor, id: &str, done: bool) -> Result<Value> {
    let changed = changing(api, actor, |db, _| tasks::set_done(db, actor, id, done))?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

/// Deletes a task for everyone who sees it.
pub fn delete_task(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    let mut st = api.hub.lock();
    let (space, updated) = tasks::delete_task(st.store.connection(), actor, id)?;
    api.hub.task_deleted(&mut st, &space, id, updated);
    Ok(())
}

pub fn set_my_day(api: &Api, actor: &Actor, id: &str, date: Option<&str>) -> Result<Value> {
    let changed = changing(api, actor, |db, clock| tasks::set_my_day(db, actor, clock, id, date))?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

pub fn set_reminder(api: &Api, actor: &Actor, id: &str, at: Option<&str>, repeat: &Change<String>) -> Result<Value> {
    let changed = changing(api, actor, |db, clock| {
        tasks::set_reminder(db, actor, clock, id, at, repeat)
    })?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

/// The caller and what it may do.
pub fn me(api: &Api, actor: &Actor) -> Result<Value> {
    reading(api, |db, clock| {
        let spaces: Vec<Value> = tasks::spaces(db, &actor.user_id)?
            .into_iter()
            .map(|(id, name, role)| json!({"id": id, "name": name, "role": role.name()}))
            .collect();
        let scopes = if actor.write {
            vec![tasks::READ, tasks::WRITE]
        } else {
            vec![tasks::READ]
        };
        Ok(json!({
            "user": {"id": actor.user_id, "name": tasks::user_name(db, &actor.user_id)?,
                     "email": tasks::me_wire(db, &actor.user_id)?["email"]},
            "scopes": scopes,
            "spaces": spaces,
            "today": today(clock),
        }))
    })
}

/// The caller changes their own name or e-mail (`PATCH /api/v1/me`; an e-mail of `""` removes it): `me` as it is
/// now. Their devices hear of it.
pub fn update_me(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    if api.hub.is_cloud() {
        return update_me_cloud(api, actor, args);
    }
    only(args, &["name", "email"])?;
    if !actor.write {
        return Err(Error::Scope);
    }
    let (name, email) = (text(args, "name")?, text(args, "email")?);
    {
        let st = api.hub.lock();
        tasks::set_profile(st.store.connection(), &actor.user_id, name.as_deref(), email.as_deref())?;
        api.hub.profile_changed(&st, &actor.user_id);
    }
    me(api, actor)
}

/// A token for the caller's own person (`write` only if the caller itself writes).
/// At most this many working tokens per person.
const TOKENS_MAX: i64 = 50;

pub fn create_token(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "scopes", "expires_in_days"])?;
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
    let st = api.hub.lock();
    // Made on this device, it stops working when the device is removed.
    let tx = st.store.connection().unchecked_transaction()?;
    if tasks::live_tokens(&tx, &actor.user_id)? >= TOKENS_MAX {
        return Err(invalid(
            "tokens",
            format!("at most {TOKENS_MAX} working tokens: revoke one first"),
        ));
    }
    let (mut shown, token) = tasks::add_token(&tx, &actor.user_id, &name, write, expires)?;
    tx.execute(
        "UPDATE api_tokens SET device_id = ? WHERE id = ?",
        [Some(device), shown["id"].as_str()],
    )?;
    tx.commit()?;
    shown["token"] = json!(token);
    Ok(shown)
}

pub fn tokens(api: &Api, actor: &Actor) -> Result<Value> {
    reading(api, |db, _| {
        Ok(json!({"tokens": tasks::tokens(db, Some(&actor.user_id))?}))
    })
}

pub fn revoke_token(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    // A token may end itself, never the person's others: those are the devices' to revoke.
    let own = actor.principal.strip_prefix("token:") == Some(id);
    if !own && !actor.principal.starts_with("device:") {
        return Err(Error::Forbidden("other tokens are revoked from a device".into()));
    }
    reading(api, |db, _| {
        if tasks::revoke_token(db, Some(&actor.user_id), id)? {
            Ok(())
        } else {
            Err(Error::NotFound("token"))
        }
    })
}

/// `PATCH /api/v1/me` on a cloud hub: the name as anywhere; a new `email` gets a code by mail first (`pending:
/// "email"`), which `email_code` then confirms (`Hub::email_change`).
fn update_me_cloud(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "email", "email_code"])?;
    if !actor.write {
        return Err(Error::Scope);
    }
    let (name, email, code) = (text(args, "name")?, text(args, "email")?, text(args, "email_code")?);
    let change = {
        let mut st = api.hub.lock();
        let change = api
            .hub
            .email_change(&mut st, &actor.user_id, email.as_deref(), code.as_deref())?;
        tasks::set_profile(st.store.connection(), &actor.user_id, name.as_deref(), None)?;
        api.hub.profile_changed(&st, &actor.user_id);
        change
    };
    let mut me = me(api, actor)?;
    if change == crate::hub::EmailChange::Pending {
        me["pending"] = json!("email");
    }
    Ok(me)
}

/// `GET /api/v1/me/export` (a cloud hub, a device's token): everything the caller can read (`tasks::export`).
pub fn export(api: &Api, actor: &Actor) -> Result<Value> {
    if !actor.principal.starts_with("device:") {
        return Err(Error::Scope);
    }
    reading(api, |db, clock| tasks::export(db, actor, clock))
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! The operations REST and MCP share: each reads its arguments from a JSON object, checks them, runs the `tasks`
//! function and, for a change, tells the devices. A REST body and an MCP tool's arguments
//! use the same names.

use crate::db::Db;
use serde_json::{Value, json};

use super::Api;
use crate::py::Object;
use crate::tasks::{self, Actor, Change, Changed, Clock, Error, NewTask, Patch, Query, Result, invalid};

/// Reads with a database connection of its own.
macro_rules! reading {
    ($api:expr, |$db:ident, $clock:tt| $work:expr) => {{
        let mut held = $api.hub.db().await?;
        let $db = &mut held;
        let $clock = &$api.hub.config.clock;
        $work
    }};
}

/// A change of a task; the devices of its space hear of it before the answer goes.
macro_rules! changing {
    ($api:expr, $actor:expr, |$db:ident, $clock:tt| $work:expr) => {{
        let mut held = $api.hub.db().await?;
        let result = {
            let $db = &mut held;
            let $clock = &$api.hub.config.clock;
            $work
        };
        told($api, &mut held, $actor, result).await
    }};
}

async fn visible_space(db: &mut Db, actor: &Actor, list: &str) -> Result<String> {
    Ok(db
        .query_row(
            "SELECT space_id FROM list_access WHERE list_id=? AND user_id=?",
            [list, &actor.user_id],
            |row| row.get(0),
        )
        .await?)
}

async fn told(api: &Api, db: &mut Db, actor: &Actor, result: Result<Changed>) -> Result<Changed> {
    let mut changed = match result {
        Err(Error::Conflict(mut task)) => {
            task.space_id = visible_space(db, actor, &task.list_id).await?;
            return Err(Error::Conflict(task));
        }
        result => result?,
    };
    if !changed.same {
        api.hub.task_changed(db, &changed).await;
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

/// The lists the caller sees, with today's date in the hub's time zone.
pub async fn lists(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, |db, clock| {
        Ok(
            json!({"lists": tasks::list_lists(db, actor).await?, "layouts":tasks::list_layouts(db, &actor.user_id).await?, "today": today(clock)}),
        )
    })
}

pub async fn create_list(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "space_id"])?;
    let name = required(args, "name")?;
    let space = text(args, "space_id")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let list = tasks::create_list(db, actor, &name, space.as_deref()).await?;
    api.hub.list_changed(db, &list).await;
    Ok(json!({"id": list.id, "name": list.name, "space_id": list.space_id}))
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
    let list = &changed.list;
    Ok(
        json!({"id": list.id, "name": list.name, "space_id": visible_space(db,actor,&list.id).await?, "columns": list.columns_wire()}),
    )
}

/// Deletes a list and its tasks; nothing to do (already gone, or not the caller's to see) is fine too.
pub async fn delete_list(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    let mut db = api.hub.db().await?;
    let db = &mut db;
    if let Some(gone) = tasks::delete_list(db, actor, id, crate::store::now_ms()).await? {
        api.hub.list_deleted(db, &gone).await;
    }
    Ok(())
}

/// Everyone on this hub (on a cloud hub, everyone the caller knows), to put in a space.
pub async fn people(api: &Api, actor: &Actor) -> Result<Value> {
    if api.hub.is_cloud() {
        // A cloud hub: only the caller and the people they share a space with.
        return reading!(api, |db, _| {
            Ok(json!({"people": tasks::people_of(db, &actor.user_id).await?}))
        });
    }
    reading!(api, |db, _| Ok(json!({"people": tasks::people(db).await?})))
}

/// The caller's spaces and their people.
pub async fn spaces(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, |db, _| tasks::team_of(db, &actor.user_id).await)
}

/// How a team is doing (`team::overview`), over the last `days` days.
pub async fn team_overview(api: &Api, actor: &Actor, space: &str, args: &Object) -> Result<Value> {
    only(args, &["days"])?;
    let days = integer(args, "days")?;
    reading!(api, |db, clock| super::team::overview(db, actor, clock, space, days)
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
    let (space, list, replayed) = tasks::create_space_once(db, actor, &name, key).await?;
    if !replayed {
        api.hub.member_put(db, &space, &actor.user_id, true).await;
    }
    Ok((
        json!({"id":space,"name":crate::py::clean(&name,tasks::LIST_NAME_MAX),"list":{"id":list.id,"name":list.name}}),
        replayed,
    ))
}

pub async fn set_member(api: &Api, actor: &Actor, space: &str, person: &str, args: &Object) -> Result<Value> {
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
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let changed = tasks::remove_member(db, actor, space, person).await?;
    api.hub.member_removed(db, space, person, &changed).await;
    Ok(())
}

pub async fn list_personal_plan(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, |db, clock| {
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

pub async fn set_personal_plan(api: &Api, actor: &Actor, id: &str, args: &Object) -> Result<Value> {
    only(args, &["day"])?;
    if !args.contains_key("day") {
        return Err(invalid("day", "is required (null removes the personal selection)"));
    }
    let day = text(args, "day")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    tasks::set_personal_plan(db, actor, id, day.as_deref()).await?;
    api.hub.send_users(
        &api.hub.lock(),
        std::slice::from_ref(&actor.user_id),
        &json!({"t":"team_plan_changed","task_id":id,"day":day}),
    );
    Ok(json!({"task_id":id,"day":day}))
}
pub async fn invite_list(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, |db, _| Ok(
        json!({"invites": tasks::space_invites(db, actor).await?})
    ))
}

pub async fn board_invite(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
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
    let mut db = api.hub.db().await?;
    let db = &mut db;
    tasks::revoke_space_invite(db, actor, invite).await?;
    Ok(json!({}))
}
pub async fn list_comments(api: &Api, actor: &Actor, id: &str) -> Result<Value> {
    reading!(api, |db, _| {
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

pub async fn list_tasks(api: &Api, actor: &Actor, query: &Query) -> Result<Value> {
    reading!(api, |db, clock| {
        let page = tasks::list_tasks(db, actor, clock, query).await?;
        Ok(json!({
            "tasks": page.tasks.iter().map(|task| task.api(clock)).collect::<Vec<_>>(),
            "next_cursor": page.next_cursor,
        }))
    })
}

pub async fn get_task(api: &Api, actor: &Actor, id: &str) -> Result<(Value, i64)> {
    reading!(api, |db, clock| {
        let mut task = tasks::get_task(db, actor, id).await?;
        task.space_id = visible_space(db, actor, &task.list_id).await?;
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
pub async fn create_task(api: &Api, actor: &Actor, args: &Object, key: Option<&str>) -> Result<(Value, bool)> {
    only(args, &[&CREATE_FIELDS[..], &["request_id"]].concat())?;
    let list_name = text(args, "list_name")?;
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let clock = api.hub.config.clock.clone();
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
    let mut created = tasks::create_task(db, actor, &clock, &new, key).await?;
    if !created.replayed {
        api.hub
            .task_changed(db, &tasks::Changed::of(None, created.task.clone(), &actor.user_id))
            .await;
    }
    created.task.space_id = visible_space(db, actor, &created.task.list_id).await?;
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

pub async fn update_task(api: &Api, actor: &Actor, id: &str, patch: &Patch, version: Option<i64>) -> Result<Value> {
    let changed = changing!(api, actor, |db, clock| {
        tasks::update_task(db, actor, clock, id, patch, version).await
    })?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

pub async fn set_done(api: &Api, actor: &Actor, id: &str, done: bool) -> Result<Value> {
    let changed = changing!(api, actor, |db, _| tasks::set_done(db, actor, id, done).await)?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

/// Deletes a task for everyone who sees it.
pub async fn delete_task(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let (space, updated) = tasks::delete_task(db, actor, id).await?;
    api.hub.task_deleted(db, &space, id, updated).await;
    Ok(())
}

pub async fn set_my_day(api: &Api, actor: &Actor, id: &str, date: Option<&str>) -> Result<Value> {
    let changed = changing!(api, actor, |db, clock| tasks::set_my_day(db, actor, clock, id, date)
        .await)?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

pub async fn set_reminder(
    api: &Api,
    actor: &Actor,
    id: &str,
    at: Option<&str>,
    repeat: &Change<String>,
) -> Result<Value> {
    let changed = changing!(api, actor, |db, clock| {
        tasks::set_reminder(db, actor, clock, id, at, repeat).await
    })?;
    Ok(written(&changed.task, &api.hub.config.clock, !changed.same))
}

/// The caller and what it may do.
pub async fn me(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, |db, clock| {
        let spaces: Vec<Value> = tasks::spaces(db, &actor.user_id)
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
                     "email": tasks::me_wire(db, &actor.user_id).await?["email"]},
            "scopes": scopes,
            "spaces": spaces,
            "today": today(clock),
        }))
    })
}

/// The caller changes their own name or e-mail (`PATCH /api/v1/me`; an e-mail of `""` removes it): `me` as it is
/// now. Their devices hear of it.
pub async fn update_me(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    if api.hub.is_cloud() {
        return update_me_cloud(api, actor, args).await;
    }
    only(args, &["name", "email"])?;
    if !actor.write {
        return Err(Error::Scope);
    }
    let (name, email) = (text(args, "name")?, text(args, "email")?);
    {
        let mut db = api.hub.db().await?;
        let db = &mut db;
        tasks::set_profile(db, &actor.user_id, name.as_deref(), email.as_deref()).await?;
        api.hub.profile_changed(db, &actor.user_id).await;
    }
    me(api, actor).await
}

/// A token for the caller's own person (`write` only if the caller itself writes).
/// At most this many working tokens per person.
const TOKENS_MAX: i64 = 50;

pub async fn create_token(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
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
    let mut db = api.hub.db().await?;
    let db = &mut db;
    // Made on this device, it stops working when the device is removed.
    let mut tx = db.begin().await?;
    tasks::lock_person(&mut tx, &actor.user_id).await?;
    if tasks::live_tokens(&mut tx, &actor.user_id).await? >= TOKENS_MAX {
        return Err(invalid(
            "tokens",
            format!("at most {TOKENS_MAX} working tokens: revoke one first"),
        ));
    }
    let (mut shown, token) = tasks::add_token(&mut tx, &actor.user_id, &name, write, expires).await?;
    tx.execute(
        "UPDATE api_tokens SET device_id = ? WHERE id = ?",
        [Some(device), shown["id"].as_str()],
    )
    .await?;
    tx.commit().await?;
    shown["token"] = json!(token);
    Ok(shown)
}

pub async fn tokens(api: &Api, actor: &Actor) -> Result<Value> {
    reading!(api, |db, _| {
        Ok(json!({"tokens": tasks::tokens(db, Some(&actor.user_id)).await?}))
    })
}

pub async fn revoke_token(api: &Api, actor: &Actor, id: &str) -> Result<()> {
    // A token may end itself, never the person's others: those are the devices' to revoke.
    let own = actor.principal.strip_prefix("token:") == Some(id);
    if !own && !actor.principal.starts_with("device:") {
        return Err(Error::Forbidden("other tokens are revoked from a device".into()));
    }
    reading!(api, |db, _| {
        if tasks::revoke_token(db, Some(&actor.user_id), id).await? {
            Ok(())
        } else {
            Err(Error::NotFound("token"))
        }
    })
}

/// `PATCH /api/v1/me` on a cloud hub: the name as anywhere; a new `email` gets a code by mail first (`pending:
/// "email"`), which `email_code` then confirms (`Hub::email_change`).
async fn update_me_cloud(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["name", "email", "email_code"])?;
    if !actor.write {
        return Err(Error::Scope);
    }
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
    reading!(api, |db, clock| tasks::export(db, actor, clock).await)
}

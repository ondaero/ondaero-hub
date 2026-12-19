// SPDX-License-Identifier: GPL-3.0-or-later
//! MCP planning operations. The hub's nested transactions are savepoints. Only the
//! outer commit publishes a batch, and only then do we notify devices.
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Api;
use super::ops::{self, integer, only, required, text};
use crate::db::Db;
use crate::py::Object;
use crate::tasks::{self, Actor, Changed, Clock, Error, Result, invalid};
use crate::{agents, random, work};

pub const MAX: usize = 25;
const LIFETIME: Duration = Duration::from_secs(300);

fn items<'a>(args: &'a Object, key: &str) -> Result<Vec<&'a Object>> {
    only(args, &[key])?;
    args.get(key)
        .and_then(Value::as_array)
        .filter(|a| (1..=MAX).contains(&a.len()))
        .ok_or_else(|| invalid(key, format!("give 1 to {MAX} items")))?
        .iter()
        .map(|v| v.as_object().ok_or_else(|| invalid(key, "expected objects")))
        .collect()
}

fn version(item: &Object) -> Result<i64> {
    integer(item, "expected_version")?
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("expected_version", "give the version you read"))
}

pub async fn create_lists(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    let rows = items(args, "lists")?;
    let mut db = api.hub.db().await?;
    let mut tx = db.begin().await?;
    let mut made = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        only(row, &["name", "space_id"])?;
        let name = required(row, "name")?;
        let space = text(row, "space_id")?;
        // Asked again, an agent gets the board it has (also one made a line above), as from create_list.
        if let Some(list) = ops::known_list(&mut tx, actor, &name, space.as_deref()).await? {
            let mut known = list.wire();
            known["created"] = json!(false);
            out.push(known);
            continue;
        }
        let list = tasks::create_list(&mut tx, actor, &name, space.as_deref()).await?;
        agents::did(&mut tx, actor, "board_created", Some(&list.id), None).await?;
        let mut new = list.wire();
        new["created"] = json!(true);
        out.push(new);
        made.push(list);
    }
    tx.commit().await?;
    for list in &made {
        api.hub.list_changed(&mut db, list).await;
    }
    Ok(json!({"lists":out}))
}

pub async fn create_tasks(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    let rows = items(args, "tasks")?;
    let mut db = api.hub.db().await?;
    let clock = &tasks::clock_of(&mut db, &api.hub.config.clock, &actor.user_id).await?;
    let mut tx = db.begin().await?;
    let mut made = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        let new = ops::new_task(&mut tx, actor, row).await?;
        let key = text(row, "request_id")?;
        let mut result = tasks::create_task(&mut tx, actor, clock, &new, key.as_deref()).await?;
        let task = &mut result.task;
        if !result.replayed {
            agents::did(&mut tx, actor, "created", Some(&task.list_id), Some(&task.id)).await?;
            made.push(Changed::of(None, task.clone(), &actor.user_id));
        }
        task.space_id = ops::visible_space(&mut tx, actor, &task.list_id).await?;
        out.push(ops::written(task, clock, !result.replayed));
    }
    tx.commit().await?;
    for change in &made {
        api.hub.task_changed(&mut db, change).await;
    }
    Ok(json!({"tasks":out}))
}

pub async fn subtasks(api: &Api, actor: &Actor, name: &str, args: &Object) -> Result<Value> {
    let id = required(args, "task_id")?;
    let (task, current) = ops::get_task(api, actor, &id).await?;
    let expected = version(args)?;
    if current != expected {
        return Err(invalid("expected_version", "the parent changed, read its steps again"));
    }
    let mut steps = task["subtasks"].as_array().cloned().unwrap_or_default();
    if name == "create_subtasks" {
        only(args, &["task_id", "expected_version", "subtasks"])?;
        let add = args
            .get("subtasks")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty() && a.len() + steps.len() <= tasks::SUBTASKS_MAX)
            .ok_or_else(|| invalid("subtasks", "add at least one step, up to 100 in total"))?;
        let mut position = steps.iter().filter_map(|s| s["position"].as_i64()).max().unwrap_or(-1);
        for step in add {
            let fields = step
                .as_object()
                .ok_or_else(|| invalid("subtasks", "expected objects"))?;
            only(fields, &["title", "done", "assignee_ids"])?;
            let mut next = step.clone();
            position = position.saturating_add(1);
            next["id"] = json!(random::id());
            next["position"] = json!(position);
            steps.push(next);
        }
    } else {
        only(
            args,
            &[
                "task_id",
                "expected_version",
                "subtask_id",
                "title",
                "done",
                "assignee_ids",
            ],
        )?;
        let key = required(args, "subtask_id")?;
        let step = steps
            .iter_mut()
            .find(|s| s["id"] == key)
            .ok_or(Error::NotFound("subtask"))?;
        if args.len() == 3 {
            return Err(invalid("subtask_id", "give a change"));
        }
        for field in ["title", "done", "assignee_ids"] {
            if let Some(value) = args.get(field) {
                step[field] = value.clone();
            }
        }
    }
    for step in &steps {
        if !step["title"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= tasks::TITLE_MAX)
            || step.get("done").is_some_and(|v| !v.is_boolean())
        {
            return Err(invalid("subtasks", "give a nonempty title and a boolean for done"));
        }
    }
    let patch = ops::patch_of(&Object::from_iter([("subtasks".into(), Value::Array(steps))]), &[])?;
    ops::update_task(api, actor, &id, &patch, Some(expected)).await
}

struct Pending {
    principal: String,
    eyes: String,
    at: Instant,
    args: Object,
    fingerprint: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Previews(HashMap<String, Pending>);

impl Previews {
    fn prune(&mut self) {
        self.0.retain(|_, p| p.at.elapsed() < LIFETIME);
    }
}

pub async fn preview(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    change(api, actor, args, None).await
}

pub async fn confirm(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["preview_id", "confirmed"])?;
    if ops::boolean(args, "confirmed")? != Some(true) {
        return Err(invalid("confirmed", "ask the user to confirm the preview first"));
    }
    let id = required(args, "preview_id")?;
    let pending = {
        let mut previews = api.previews.lock().unwrap_or_else(|e| e.into_inner());
        previews.prune();
        match previews.0.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().principal == actor.principal && entry.get().eyes == actor.eyes =>
            {
                entry.remove()
            }
            _ => return Err(Error::NotFound("preview")),
        }
    };
    change(api, actor, &pending.args, Some(&pending.fingerprint)).await
}

async fn change(api: &Api, actor: &Actor, args: &Object, expected: Option<&[u8]>) -> Result<Value> {
    let mut db = api.hub.db().await?;
    let clock = &tasks::clock_of(&mut db, &api.hub.config.clock, &actor.user_id).await?;
    let mut tx = db.begin().await?;
    let mut notify = Vec::new();
    let changes = edit_tasks(&mut tx, actor, clock, args, &mut notify).await?;
    let fingerprint = ring::digest::digest(
        &ring::digest::SHA256,
        &serde_json::to_vec(&changes).expect("JSON values"),
    );
    if let Some(expected) = expected {
        if expected != fingerprint.as_ref() {
            return Err(invalid("preview_id", "the result changed, preview again"));
        }
        tx.commit().await?;
        for change in &notify {
            api.hub.task_changed(&mut db, change).await;
        }
        return Ok(json!({"applied":true,"changes":changes}));
    }
    drop(tx); // Roll back the same edits, version checks and audit writes used by confirm.
    let id = random::token_urlsafe(24);
    let mut previews = api.previews.lock().unwrap_or_else(|e| e.into_inner());
    previews.prune();
    if previews.0.len() >= 128 || previews.0.values().filter(|p| p.eyes == actor.eyes).count() >= 8 {
        return Err(invalid("preview_id", "too many pending previews, wait five minutes"));
    }
    previews.0.insert(
        id.clone(),
        Pending {
            principal: actor.principal.clone(),
            eyes: actor.eyes.clone(),
            at: Instant::now(),
            args: args.clone(),
            fingerprint: fingerprint.as_ref().to_vec(),
        },
    );
    Ok(json!({"applied":false,"preview_id":id,"expires_in_seconds":LIFETIME.as_secs(),"changes":changes}))
}

async fn edit_tasks(
    db: &mut Db,
    actor: &Actor,
    clock: &Clock,
    args: &Object,
    notify: &mut Vec<Changed>,
) -> Result<Vec<Value>> {
    let mut seen = HashSet::new();
    let mut changes = Vec::new();
    for row in items(args, "tasks")? {
        let id = required(row, "task_id")?;
        if !seen.insert(id.clone()) || row.len() <= 2 {
            return Err(invalid("tasks", "one change per task"));
        }
        let patch = ops::patch_of(row, &["task_id", "expected_version"])?;
        work::not_anothers(db, actor, &id).await?;
        let mut old = tasks::get_task(db, actor, &id).await?;
        old.space_id = ops::visible_space(db, actor, &old.list_id).await?;
        let expected = version(row)?;
        if old.version != expected {
            return Err(Error::Conflict(Box::new(old)));
        }
        let change = match tasks::update_task(db, actor, clock, &id, &patch, Some(expected)).await {
            Err(Error::Conflict(mut task)) => {
                task.space_id = ops::visible_space(db, actor, &task.list_id).await?;
                return Err(Error::Conflict(task));
            }
            result => result?,
        };
        let before = old.api(clock);
        let mut after = change.task.api(clock);
        after["space_id"] = json!(ops::visible_space(db, actor, &change.task.list_id).await?);
        // Only show the fields that will change. The actual write time depends on confirmation.
        let mut from = Object::new();
        let mut to = Object::new();
        for (key, value) in before.as_object().unwrap() {
            if key != "updated_at" && *value != after[key] {
                from.insert(key.clone(), value.clone());
                to.insert(key.clone(), after[key].clone());
            }
        }
        changes.push(json!({"task_id":id,"title":old.title,"before":from,"after":to}));
        if !change.same {
            agents::did(db, actor, "edited", Some(&change.task.list_id), Some(&id)).await?;
            notify.push(change);
        }
    }
    Ok(changes)
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Changes shown before they are made. Two ways:
//!
//! - The assistant asks in its own chat: a preview, then `confirm_preview` within five minutes. It relies on the
//!   assistant asking.
//! - The person set that this integration's changes need their approval (`integrations.approval`): whatever it would
//!   change is kept here, and only the person, in their own Ondaero app, lets it happen. `confirm_preview` then only
//!   tells how it stands, and REST takes no change from the integration's token.
//!
//! What is applied is asked again at that moment: the rights, the versions, and that the changes are still those shown.

use serde_json::{Value, json};

use super::ops::{self, only, required};
use super::{Api, Problem, calendar, mcp, planning};
use crate::agents;
use crate::db::{Db, OptionalExtension, Row};
use crate::params;
use crate::py::Object;
use crate::random;
use crate::store::now_ms;
use crate::tasks::{self, Actor, Error, Result, invalid};

const ASSISTANT_MS: i64 = 5 * 60_000;
const PERSON_MS: i64 = 24 * 3600 * 1000;
const ASSISTANT_MAX: i64 = 8;
const PERSON_MAX: i64 = 50;
/// One that was being applied when the hub went away: what became of it is not known.
const LOST_MS: i64 = 10 * 60_000;
/// How long what was decided can be looked up.
const KEPT_MS: i64 = 30 * 24 * 3600 * 1000;

struct Change {
    id: String,
    integration: String,
    principal: String,
    tool: String,
    args: Object,
    changes: Value,
    fingerprint: String,
    by_person: bool,
    state: String,
    result: Value,
    created_ms: i64,
    expires_ms: i64,
}

const CHANGE: &str = "SELECT id, integration_id, principal, tool, args, changes, fingerprint, by_person, state, result, \
     created_ms, expires_ms FROM pending_changes";

fn change_of(row: &Row) -> crate::db::Result<Change> {
    let state: String = row.get(8)?;
    let expires_ms: i64 = row.get(11)?;
    Ok(Change {
        id: row.get(0)?,
        integration: row.get(1)?,
        principal: row.get(2)?,
        tool: row.get(3)?,
        args: serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default(),
        changes: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
        fingerprint: row.get(6)?,
        by_person: row.get::<_, i64>(7)? != 0,
        state: if state == "waiting" && expires_ms <= now_ms() {
            "expired".into()
        } else {
            state
        },
        result: serde_json::from_str(&row.get::<_, Option<String>>(9)?.unwrap_or_default()).unwrap_or_default(),
        created_ms: row.get(10)?,
        expires_ms,
    })
}

/// Of what a change does. What only goes with it (`overlaps` with other events) may differ.
fn fingerprint(changes: &[Value]) -> String {
    let mut plain = changes.to_vec();
    for change in &mut plain {
        if let Some(fields) = change.as_object_mut() {
            fields.remove("overlaps");
        }
    }
    let text = serde_json::to_vec(&plain).expect("JSON values");
    hex::encode(ring::digest::digest(&ring::digest::SHA256, &text))
}

/// Keeps a change to be confirmed: by the person in their app if this integration's changes need that, else through
/// the assistant.
pub async fn propose(api: &Api, actor: &Actor, tool: &str, args: &Object, changes: Vec<Value>) -> Result<Value> {
    let integration = agents::id_of(actor).ok_or_else(|| invalid("preview", "only for a connected assistant"))?;
    let print = fingerprint(&changes);
    let now = now_ms();
    let by_person = actor.approval;
    let (lasts, most) = if by_person {
        (PERSON_MS, PERSON_MAX)
    } else {
        (ASSISTANT_MS, ASSISTANT_MAX)
    };
    let mut db = api.hub.db().await?;
    let mut tx = db.begin().await?;
    let args_text = serde_json::to_string(args).unwrap_or_default();
    if by_person {
        // Asked again, it is the one that waits already.
        let known = format!(
            "{CHANGE} WHERE integration_id = ? AND by_person = 1 AND state = 'waiting' AND expires_ms > ? \
             AND tool = ? AND args = ? AND fingerprint = ?"
        );
        let known = tx
            .query_row(&known, params![integration, now, tool, args_text, print], change_of)
            .await
            .optional()?;
        if let Some(known) = known {
            return Ok(waiting(api, &known));
        }
    }
    let waits: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM pending_changes WHERE integration_id = ? AND by_person = ? AND state = 'waiting' \
             AND expires_ms > ?",
            params![integration, i64::from(by_person), now],
            |row| row.get(0),
        )
        .await?;
    if waits >= most {
        let wait = if by_person {
            "the person has to decide on some first"
        } else {
            "wait five minutes"
        };
        return Err(invalid("preview_id", format!("too many pending previews: {wait}")));
    }
    let change = Change {
        id: random::token_urlsafe(24),
        integration: integration.into(),
        principal: actor.principal.clone(),
        tool: tool.into(),
        args: args.clone(),
        changes: json!(changes),
        fingerprint: print,
        by_person,
        state: "waiting".into(),
        result: Value::Null,
        created_ms: now,
        expires_ms: now + lasts,
    };
    tx.execute(
        "INSERT INTO pending_changes (id, integration_id, user_id, principal, tool, args, changes, fingerprint, \
         by_person, created_ms, expires_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            change.id,
            change.integration,
            actor.user_id,
            change.principal,
            change.tool,
            args_text,
            change.changes.to_string(),
            change.fingerprint,
            i64::from(by_person),
            change.created_ms,
            change.expires_ms
        ],
    )
    .await?;
    tx.commit().await?;
    drop(db);
    if by_person {
        tell(api, &actor.user_id);
        return Ok(waiting(api, &change));
    }
    Ok(json!({"applied": false, "preview_id": change.id, "expires_in_seconds": lasts / 1000, "changes": changes}))
}

/// Where the person decides.
fn place(api: &Api) -> Value {
    let cloud = api.hub.cloud();
    json!(cloud.map(|cloud| format!("{}/app/approvals", cloud.app_url)))
}

fn waiting(api: &Api, change: &Change) -> Value {
    json!({
        "applied": false, "state": "waiting_for_person", "preview_id": change.id, "changes": change.changes,
        "expires_at": tasks::utc(change.expires_ms), "approve_at": place(api),
        "message": "Nothing is changed yet. The person decided that this connection's changes need their approval in \
            the Ondaero app (Settings, Integrations, Approvals): tell them so, and ask confirm_preview later how it \
            stands. You cannot approve it yourself.",
    })
}

fn tell(api: &Api, person: &str) {
    api.hub.send_users(
        &api.hub.lock(),
        &[person.to_string()],
        &json!({"t": "approvals_changed"}),
    );
}

/// `confirm_preview`: applies what the person approved in the chat; for one only their app approves, how it stands.
pub async fn confirm(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["preview_id", "confirmed"])?;
    if ops::boolean(args, "confirmed")? != Some(true) {
        return Err(invalid("confirmed", "ask the user to confirm the preview first"));
    }
    let change = own(api, actor, &required(args, "preview_id")?).await?;
    match change.state.as_str() {
        "waiting" if change.by_person => Ok(waiting(api, &change)),
        "waiting" if actor.approval => {
            // The person set this meanwhile.
            let mut db = api.hub.db().await?;
            let until = now_ms() + PERSON_MS;
            db.execute(
                "UPDATE pending_changes SET by_person = 1, expires_ms = ? WHERE id = ? AND state = 'waiting'",
                params![until, change.id],
            )
            .await?;
            drop(db);
            tell(api, &actor.user_id);
            Ok(waiting(
                api,
                &Change {
                    expires_ms: until,
                    ..change
                },
            ))
        }
        "waiting" => settle(api, actor, change).await,
        "applied" => {
            let mut result = change.result;
            result["already"] = json!(true);
            Ok(result)
        }
        "applying" => Err(invalid("preview_id", "it is being applied: ask again in a moment")),
        "expired" if !change.by_person => Err(Error::NotFound("preview")),
        state => Ok(json!({"applied": false, "state": state, "error": change.result["error"]})),
    }
}

/// `cancel_preview`: the person does not want it.
pub async fn cancel(api: &Api, actor: &Actor, args: &Object) -> Result<Value> {
    only(args, &["preview_id"])?;
    let change = own(api, actor, &required(args, "preview_id")?).await?;
    let cancelled = api
        .hub
        .db()
        .await?
        .execute(
            "UPDATE pending_changes SET state = 'cancelled', decided_ms = ? WHERE id = ? AND state = 'waiting'",
            params![now_ms(), change.id],
        )
        .await?
        > 0;
    if cancelled && change.by_person {
        tell(api, &actor.user_id);
    }
    let state = if cancelled { "cancelled" } else { change.state.as_str() };
    Ok(json!({"preview_id": change.id, "state": state}))
}

async fn own(api: &Api, actor: &Actor, id: &str) -> Result<Change> {
    let mut db = api.hub.db().await?;
    let found = db
        .query_row(&format!("{CHANGE} WHERE id = ?"), [id], change_of)
        .await
        .optional()?;
    found
        .filter(|change| agents::id_of(actor) == Some(&change.integration) && change.principal == actor.principal)
        .ok_or(Error::NotFound("preview"))
}

/// Applies a change, once: of two that ask at the same time one does it.
async fn settle(api: &Api, actor: &Actor, change: Change) -> Result<Value> {
    let taken = api
        .hub
        .db()
        .await?
        .execute(
            "UPDATE pending_changes SET state = 'applying', decided_ms = ? WHERE id = ? AND state = 'waiting' \
             AND expires_ms > ?",
            params![now_ms(), change.id, now_ms()],
        )
        .await?;
    if taken == 0 {
        return Err(invalid("preview_id", "it is decided or over already"));
    }
    let outcome = apply(api, actor, &change).await;
    let (state, kept) = match &outcome {
        Ok(result) => ("applied", result.clone()),
        Err(error) => ("failed", json!({"error": said(api, error)})),
    };
    let written = api
        .hub
        .db()
        .await?
        .execute(
            "UPDATE pending_changes SET state = ?, result = ? WHERE id = ?",
            params![state, kept.to_string(), change.id],
        )
        .await;
    // What was done is answered as done, also if it could not be noted.
    if let Err(error) = written {
        tracing::error!("approvals: {error}");
    }
    outcome
}

fn said(api: &Api, error: &Error) -> Value {
    let text = match error {
        Error::NotFound(what) => Error::NotFound(what),
        Error::Scope => Error::Scope,
        Error::Forbidden(message) => Error::Forbidden(message.clone()),
        Error::Invalid { field, message } => invalid(field, message.clone()),
        Error::Conflict(task) => Error::Conflict(task.clone()),
        Error::KeyReused => Error::KeyReused,
        Error::DefaultList => Error::DefaultList,
        Error::EmailTaken => Error::EmailTaken,
        Error::Calendar(trouble) => Error::Calendar(trouble.clone()),
        Error::Db(_) => return json!({"code": "internal", "message": "the hub could not do it"}),
    };
    let error = Problem::of(api, text).body["error"].clone();
    json!({"code": error["code"], "message": error["message"]})
}

async fn apply(api: &Api, actor: &Actor, change: &Change) -> Result<Value> {
    // The approval is given: what follows is the change itself.
    let actor = &Actor {
        approval: false,
        ..actor.clone()
    };
    let same = |changes: &[Value]| {
        if fingerprint(changes) == change.fingerprint {
            Ok(())
        } else {
            Err(invalid("preview_id", "the result changed, preview again"))
        }
    };
    match change.tool.as_str() {
        planning::PREVIEW => {
            let changes = planning::edit(api, actor, &change.args, Some(&same)).await?;
            Ok(json!({"applied": true, "changes": changes}))
        }
        tool if calendar::CHANGES.contains(&tool) => {
            let plan = calendar::plan(api, actor, tool, &change.args).await?;
            same(&plan.changes())?;
            calendar::apply(api, actor, plan).await
        }
        tool => {
            same(&describe(api, actor, tool, &change.args).await?)?;
            let done = Box::pin(mcp::run(api, actor, tool, &change.args)).await?;
            let done = done.ok_or(Error::NotFound("tool"))?;
            Ok(json!({"applied": true, "result": done}))
        }
    }
}

/// A change by a tool without a preview of its own, as the person reads it: the tool, its arguments, and the names
/// behind the ids. The versions are in it, so a task edited meanwhile is not changed as if it were not.
async fn describe(api: &Api, actor: &Actor, tool: &str, args: &Object) -> Result<Vec<Value>> {
    let batch = ["tasks", "lists"].iter().find_map(|key| args.get(*key)?.as_array());
    let items: Vec<&Object> = match batch {
        Some(items) => items.iter().filter_map(Value::as_object).collect(),
        None => vec![args],
    };
    let mut out = Vec::new();
    for item in items {
        out.push(one(api, actor, tool, item).await?);
    }
    Ok(out)
}

/// One change in words: ids the person cannot read become names.
async fn one(api: &Api, actor: &Actor, tool: &str, args: &Object) -> Result<Value> {
    let mut shown = json!({"tool": tool});
    let mut list = ops::text(args, "list_id")?;
    if let Some(id) = ops::text(args, "task_id")? {
        let (task, version) = ops::get_task(api, actor, &id).await?;
        shown["task_id"] = json!(id);
        shown["title"] = task["title"].clone();
        shown["version"] = json!(version);
        list = list.or(task["list_id"].as_str().map(str::to_string));
    }
    let mut db = api.hub.db().await?;
    let mut after = args.clone();
    for id in [
        "task_id",
        "list_id",
        "space_id",
        "request_id",
        "expected_version",
        "column_id",
    ] {
        after.remove(id);
    }
    if let Some(list) = list {
        let lists = tasks::lists_of(&mut db, &actor.eyes).await?;
        let list = lists.into_iter().find(|known| known.id == list);
        let list = list.ok_or(Error::NotFound("list"))?;
        if let Some(id) = ops::text(args, "column_id")? {
            let column = list.columns.iter().find(|column| column.id == id);
            after.insert("column".into(), json!(column.ok_or(Error::NotFound("column"))?.name));
        }
        shown["list"] = json!(list.name);
    }
    if let Some(space) = ops::text(args, "space_id")? {
        let spaces = tasks::spaces(&mut db, &actor.eyes).await?;
        let space = spaces.into_iter().find(|(id, _, _)| *id == space);
        shown["space"] = json!(space.ok_or(Error::NotFound("space"))?.1);
    }
    let people = tasks::people_of(&mut db, &actor.user_id).await?;
    let name = |id: &Value| {
        let known = people.iter().find(|person| person["id"] == *id);
        known.map_or_else(|| id.clone(), |person| person["name"].clone())
    };
    if let Some(ids) = args.get("assignee_ids").and_then(Value::as_array) {
        after.insert("assignee_ids".into(), ids.iter().map(name).collect());
    }
    if let Some(members) = args.get("members").and_then(Value::as_array) {
        let members = members
            .iter()
            .map(|member| json!({"name": name(&member["person_id"]), "role": member["role"]}));
        after.insert("members".into(), members.collect());
    }
    // What is new is called by the name it gets.
    if shown["title"].is_null()
        && let Some(title) = after.remove("title").or_else(|| after.remove("name"))
    {
        shown["title"] = title;
    }
    shown["after"] = json!(after);
    Ok(shown)
}

/// A tool called by an integration whose changes need the person: kept for them instead of done.
pub async fn instead(api: &Api, actor: &Actor, tool: &str, args: &Object) -> Result<Value> {
    if !actor.write {
        return Err(Error::Scope);
    }
    if tool == "update_task" {
        // Shown with what it was before and will be.
        let args = Object::from_iter([("tasks".to_string(), json!([args]))]);
        return planning::preview(api, actor, &args).await;
    }
    let changes = describe(api, actor, tool, args).await?;
    propose(api, actor, tool, args, changes).await
}

// The person's side, only from their own app

fn wire(change: &Change, name: &str) -> Value {
    json!({
        "id": change.id,
        "integration": {"id": change.integration, "name": name},
        "tool": change.tool,
        "changes": change.changes,
        "state": change.state,
        "created_at": tasks::utc(change.created_ms),
        "expires_at": tasks::utc(change.expires_ms),
        "error": change.result["error"],
    })
}

/// What waits for the person, oldest first, and what was decided last.
pub async fn list(api: &Api, actor: &Actor) -> Result<Value> {
    agents::own_app(actor)?;
    let mut db = api.hub.db().await?;
    let names: std::collections::HashMap<String, String> = db
        .query_map(
            "SELECT id, name FROM integrations WHERE user_id = ?",
            [&actor.user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await?
        .into_iter()
        .collect();
    let shown = |change: &Change| wire(change, names.get(&change.integration).map_or("", String::as_str));
    let query = format!(
        "{CHANGE} WHERE user_id = ? AND by_person = 1 AND state = 'waiting' AND expires_ms > ? ORDER BY created_ms, id"
    );
    let waiting = db
        .query_map(&query, params![actor.user_id, now_ms()], change_of)
        .await?;
    let query = format!(
        "{CHANGE} WHERE user_id = ? AND by_person = 1 AND (state <> 'waiting' OR expires_ms <= ?) \
         ORDER BY COALESCE(decided_ms, expires_ms) DESC, id LIMIT 20"
    );
    let decided = db
        .query_map(&query, params![actor.user_id, now_ms()], change_of)
        .await?;
    Ok(json!({
        "waiting": waiting.iter().map(shown).collect::<Vec<_>>(),
        "decided": decided.iter().map(shown).collect::<Vec<_>>(),
    }))
}

/// The person's answer. Approved, it is done at once as the integration, if that still may: one disconnected or cut
/// since then changes nothing.
pub async fn decide(api: &Api, actor: &Actor, id: &str, approve: bool) -> Result<Value> {
    agents::own_app(actor)?;
    let mut db = api.hub.db().await?;
    let query = format!("{CHANGE} WHERE id = ? AND user_id = ? AND by_person = 1");
    let change = db
        .query_row(&query, [id, &actor.user_id], change_of)
        .await
        .optional()?
        .ok_or(Error::NotFound("approval"))?;
    if change.state != "waiting" {
        // Answered twice (or on two devices): how it stands.
        return Ok(json!({"state": change.state, "error": change.result["error"]}));
    }
    if !approve {
        db.execute(
            "UPDATE pending_changes SET state = 'rejected', decided_ms = ? WHERE id = ? AND state = 'waiting'",
            params![now_ms(), id],
        )
        .await?;
        drop(db);
        tell(api, &actor.user_id);
        return Ok(json!({"state": "rejected"}));
    }
    let caller = agents::caller(&mut db, &change.integration, true, change.principal.clone()).await?;
    let gone = || invalid("integration", "this connection may not change anything any more");
    let caller = caller.filter(|caller| caller.write && caller.user_id == actor.user_id);
    let caller = match caller {
        Some(caller) => caller,
        None => {
            db.execute(
                "UPDATE pending_changes SET state = 'failed', result = ?, decided_ms = ? \
                 WHERE id = ? AND state = 'waiting'",
                params![json!({"error": said(api, &gone())}).to_string(), now_ms(), id],
            )
            .await?;
            return Ok(json!({"state": "failed", "error": said(api, &gone())}));
        }
    };
    drop(db);
    let outcome = settle(api, &caller, change).await;
    tell(api, &actor.user_id);
    match outcome {
        Ok(result) => Ok(json!({"state": "applied", "result": result})),
        Err(Error::Db(error)) => Err(Error::Db(error)),
        Err(error) => Ok(json!({"state": "failed", "error": said(api, &error)})),
    }
}

pub async fn forget_old(db: &mut Db) -> Result<()> {
    let now = now_ms();
    db.execute(
        "DELETE FROM pending_changes WHERE created_ms < ? OR (by_person = 0 AND expires_ms < ?)",
        params![now - KEPT_MS, now - 24 * 3600 * 1000],
    )
    .await?;
    db.execute(
        "UPDATE pending_changes SET state = 'failed', result = ? WHERE state = 'applying' AND decided_ms < ?",
        params![
            json!({"error": {"code": "unknown", "message": "the hub stopped while it was applied: look at the data"}})
                .to_string(),
            now - LOST_MS
        ],
    )
    .await?;
    Ok(())
}

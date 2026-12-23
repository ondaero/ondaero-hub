// SPDX-License-Identifier: GPL-3.0-or-later
//! Outside integrations (MCP clients signed in with OAuth, API tokens): what each may see and change, and what it did.
//! How several of them share the work on tasks is in `work`.
//!
//! An integration never asks as its person. It asks as its own `eyes` (`via:<id>`), and the views `agent_access` and
//! `agent_spaces` answer for them: the person's role, cut by the space's policy (its owners set it), by what the person
//! keeps from every integration, and by what this one was given. "No" at any level wins, and the views are read with
//! each query, so a change works at once for tokens given out before.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::db::{Db, OptionalExtension};
use crate::params;
use crate::py::{self, Object};
use crate::store::now_ms;
use crate::tasks::{self, Actor, Error, Result, invalid};

/// What an integration's eyes start with. A person's id is hexadecimal, so never this.
pub const VIA: &str = "via:";
/// What an integration did is kept this long.
const LOG_MS: i64 = 90 * 24 * 3600 * 1000;
const GRANTS_MAX: usize = 500;

pub fn is_integration(eyes: &str) -> bool {
    eyes.starts_with(VIA)
}

/// The view that says which lists these eyes see.
pub fn lists_view(eyes: &str) -> &'static str {
    if is_integration(eyes) {
        "agent_access"
    } else {
        "list_access"
    }
}

/// The view (or table) that says which spaces these eyes see.
pub fn spaces_view(eyes: &str) -> &'static str {
    if is_integration(eyes) {
        "agent_spaces"
    } else {
        "space_members"
    }
}

/// The integration behind a caller, if it is one.
pub fn id_of(actor: &Actor) -> Option<&str> {
    actor.eyes.strip_prefix(VIA)
}

/// Only a person's own app manages integrations: no integration may widen what it, or another one, was given.
pub fn own_app(actor: &Actor) -> Result<()> {
    if actor.principal.starts_with("device:") {
        Ok(())
    } else {
        Err(Error::Forbidden(
            "integrations are managed in the Ondaero app, not by an integration".into(),
        ))
    }
}

/// What an integration given only some spaces never does: who is in a space, invitations, removing a whole board.
pub fn not_limited(actor: &Actor) -> Result<()> {
    if actor.limited {
        Err(Error::Forbidden(
            "an integration may not do this: do it in the Ondaero app".into(),
        ))
    } else {
        Ok(())
    }
}

// What an integration is given

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub space_id: String,
    /// One board, or the whole space when empty.
    pub list_id: String,
    pub access: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub all_spaces: bool,
    pub create_spaces: bool,
    pub given: Vec<Grant>,
    /// The person's connected calendars: `read`, `write`, or none.
    pub calendar: Option<String>,
    /// Its changes wait for the person's approval.
    pub approval: bool,
    /// It may send notifications to the person's devices.
    pub notify: bool,
}

impl Grants {
    /// Everything the person has (a self-hosted hub's own tokens, as before there were grants).
    pub fn everything() -> Grants {
        Grants {
            all_spaces: true,
            create_spaces: true,
            ..Grants::default()
        }
    }

    pub fn wire(&self) -> Value {
        json!({
            "all_spaces": self.all_spaces,
            "create_spaces": self.create_spaces,
            "calendar": self.calendar,
            "approval": self.approval,
            "notify": self.notify,
            "spaces": self.given.iter().map(|grant| json!({
                "space_id": grant.space_id,
                "list_id": (!grant.list_id.is_empty()).then_some(&grant.list_id),
                "access": grant.access,
            })).collect::<Vec<_>>(),
        })
    }
}

fn access_word(value: &Value, field: &str) -> Result<String> {
    match value.as_str() {
        Some(word @ ("off" | "read" | "write")) => Ok(word.into()),
        _ => Err(invalid(field, "off, read or write")),
    }
}

fn flag(args: &Object, key: &str) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(key, "true or false")),
    }
}

/// Reads `{"all_spaces", "create_spaces", "spaces": [{"space_id", "list_id"?, "access"}]}` and checks each against what
/// the person sees and what the space's owners allow.
pub async fn grants_of(db: &mut Db, person: &str, args: &Object) -> Result<Grants> {
    let given = match args.get("spaces") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) if items.len() <= GRANTS_MAX => items.clone(),
        Some(_) => return Err(invalid("spaces", format!("a list of at most {GRANTS_MAX}"))),
    };
    let mut grants = Grants {
        all_spaces: flag(args, "all_spaces")?,
        create_spaces: flag(args, "create_spaces")?,
        given: Vec::new(),
        calendar: match args.get("calendar") {
            None | Some(Value::Null) => None,
            Some(value) => Some(access_word(value, "calendar")?),
        },
        approval: flag(args, "approval")?,
        notify: flag(args, "notify")?,
    };
    if given.is_empty() {
        return Ok(grants);
    }
    if grants.all_spaces {
        return Err(invalid("spaces", "either all_spaces or a list of spaces, not both"));
    }
    let spaces: HashSet<String> = tasks::spaces(db, person)
        .await?
        .into_iter()
        .map(|space| space.0)
        .collect();
    let lists: HashMap<String, String> = tasks::lists_of(db, person)
        .await?
        .into_iter()
        .map(|list| (list.id, list.space_id))
        .collect();
    let policies = policies(db, person).await?;
    let mut seen = HashSet::new();
    for item in &given {
        let space_id = item["space_id"].as_str().unwrap_or_default().to_string();
        let list_id = item["list_id"].as_str().unwrap_or_default().to_string();
        let access = access_word(&item["access"], "access")?;
        if !spaces.contains(&space_id) {
            return Err(Error::NotFound("space"));
        }
        if !list_id.is_empty() && lists.get(&list_id) != Some(&space_id) {
            return Err(Error::NotFound("list"));
        }
        if !seen.insert((space_id.clone(), list_id.clone())) {
            return Err(invalid("spaces", "a space or a board is there twice"));
        }
        let policy = policies.get(&space_id).map_or("write", |policy| policy.0.as_str());
        if access != "off" && (policy == "off" || (policy == "read" && access == "write")) {
            return Err(Error::Forbidden(
                "the space's owner does not let integrations do this there".into(),
            ));
        }
        grants.given.push(Grant {
            space_id,
            list_id,
            access,
        });
    }
    Ok(grants)
}

async fn write_grants(tx: &mut Db, id: &str, grants: &Grants) -> Result<()> {
    tx.execute("DELETE FROM integration_grants WHERE integration_id = ?", [id])
        .await?;
    for grant in &grants.given {
        give(tx, id, &grant.space_id, &grant.list_id, &grant.access).await?;
    }
    Ok(())
}

/// Gives an integration one space or board more (the person's choice, or a space it made itself where it may).
pub async fn give(tx: &mut Db, id: &str, space: &str, list: &str, access: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO integration_grants (integration_id, space_id, list_id, access) VALUES (?, ?, ?, ?)",
        params![id, space, list, access],
    )
    .await?;
    Ok(())
}

/// A new integration of `person`. `access` is the most it may do anywhere: `read`, `write`, or `full` (as the person
/// themselves; only a self-hosted hub's own tokens).
pub struct NewIntegration<'a> {
    pub id: &'a str,
    pub person: &'a str,
    pub kind: &'a str,
    pub client_id: Option<&'a str>,
    pub name: &'a str,
    pub access: &'a str,
}

pub async fn add(tx: &mut Db, new: &NewIntegration<'_>, grants: &Grants) -> Result<()> {
    tx.execute(
        "INSERT INTO integrations (id, eyes, user_id, kind, client_id, name, access, all_spaces, create_spaces, \
         calendar, approval, notify, created_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            new.id,
            format!("{VIA}{}", new.id),
            new.person,
            new.kind,
            new.client_id,
            new.name,
            new.access,
            i64::from(grants.all_spaces),
            i64::from(grants.create_spaces),
            grants.calendar.as_deref().unwrap_or("off"),
            i64::from(grants.approval),
            i64::from(grants.notify),
            now_ms()
        ],
    )
    .await?;
    write_grants(tx, new.id, grants).await
}

/// Who asks with a token of the integration `id`; `None` once it is revoked. Its last use is written at most once a
/// minute.
pub async fn caller(db: &mut Db, id: &str, write: bool, principal: String) -> Result<Option<Actor>> {
    let found: Option<(String, String, Option<i64>, i64)> = db
        .query_row(
            "SELECT user_id, access, last_used_ms, approval FROM integrations WHERE id = ? AND revoked_ms IS NULL",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .await
        .optional()?;
    let Some((user_id, access, last_used, approval)) = found else {
        return Ok(None);
    };
    let now = now_ms();
    if last_used.is_none_or(|last| last < now - 60_000) {
        db.execute(
            "UPDATE integrations SET last_used_ms = ? WHERE id = ?",
            params![now, id],
        )
        .await?;
    }
    Ok(Some(Actor {
        user_id,
        eyes: format!("{VIA}{id}"),
        limited: access != "full",
        write: write && access != "read",
        approval: approval != 0,
        principal,
    }))
}

/// Whether the integration may make new spaces.
pub async fn may_create_spaces(db: &mut Db, id: &str) -> Result<bool> {
    Ok(db
        .query_row("SELECT create_spaces FROM integrations WHERE id = ?", [id], |row| {
            row.get::<_, i64>(0)
        })
        .await
        .optional()?
        .is_some_and(|may| may != 0))
}

/// The name of an integration that may send notifications to its person's devices; `None` if it may not.
pub async fn notifies_as(db: &mut Db, id: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT name FROM integrations WHERE id = ? AND notify = 1 AND revoked_ms IS NULL",
            [id],
            |row| row.get(0),
        )
        .await
        .optional()?)
}

/// The person's integrations, each with what it is given.
pub async fn integrations(db: &mut Db, person: &str) -> Result<Vec<Value>> {
    let mut grants: HashMap<String, Vec<Value>> = HashMap::new();
    let query = "SELECT g.integration_id, g.space_id, g.list_id, g.access FROM integration_grants g \
         JOIN integrations i ON i.id = g.integration_id WHERE i.user_id = ? ORDER BY g.space_id, g.list_id";
    for (id, space, list, access) in db
        .query_map(query, [person], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .await?
    {
        grants.entry(id).or_default().push(json!({
            "space_id": space, "list_id": (!list.is_empty()).then_some(list), "access": access,
        }));
    }
    let now = now_ms();
    let query = "SELECT i.id, i.kind, i.client_id, i.name, i.access, i.all_spaces, i.create_spaces, i.created_ms, \
             i.last_used_ms, t.expires_ms, \
             (SELECT MAX(o.expires_ms) FROM oauth_tokens o WHERE o.integration_id = i.id AND o.used_ms IS NULL), \
             i.calendar, i.approval, i.notify FROM integrations i LEFT JOIN api_tokens t ON t.id = i.id \
         WHERE i.user_id = ? AND i.revoked_ms IS NULL ORDER BY i.created_ms DESC, i.id";
    Ok(db
        .query_map(query, [person], |row| {
            let id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let expires: Option<i64> = if kind == "oauth" { row.get(10)? } else { row.get(9)? };
            let over = match expires {
                Some(at) => at <= now,
                None => kind == "oauth",
            };
            Ok(json!({
                "id": id,
                "kind": kind,
                "client_id": row.get::<_, Option<String>>(2)?,
                "name": row.get::<_, String>(3)?,
                "access": row.get::<_, String>(4)?,
                "all_spaces": row.get::<_, i64>(5)? != 0,
                "create_spaces": row.get::<_, i64>(6)? != 0,
                "calendar": row.get::<_, String>(11)?,
                "approval": row.get::<_, i64>(12)? != 0,
                "notify": row.get::<_, i64>(13)? != 0,
                "created_at": tasks::utc(row.get(7)?),
                "last_used_at": row.get::<_, Option<i64>>(8)?.map(tasks::utc),
                "expires_at": expires.map(tasks::utc),
                "status": if over { "expired" } else { "active" },
                "spaces": grants.get(&id).cloned().unwrap_or_default(),
            }))
        })
        .await?)
}

async fn owned(db: &mut Db, person: &str, id: &str) -> Result<()> {
    db.query_row(
        "SELECT 1 FROM integrations WHERE id = ? AND user_id = ? AND revoked_ms IS NULL",
        [id, person],
        |row| row.get::<_, i64>(0),
    )
    .await
    .optional()?
    .map(|_| ())
    .ok_or(Error::NotFound("integration"))
}

/// Changes an integration's name, its most, or what it is given. It works with its very next request.
pub async fn update(db: &mut Db, actor: &Actor, id: &str, args: &Object) -> Result<()> {
    own_app(actor)?;
    owned(db, &actor.user_id, id).await?;
    let name = args.get("name").and_then(Value::as_str).map(|name| py::clean(name, 60));
    if name.as_deref() == Some("") {
        return Err(invalid("name", "a name is needed"));
    }
    let access = match args.get("access") {
        None | Some(Value::Null) => None,
        Some(value) => match access_word(value, "access")?.as_str() {
            "off" => return Err(invalid("access", "read or write (DELETE disconnects it)")),
            word => Some(word.to_string()),
        },
    };
    let grants = match ["spaces", "all_spaces", "create_spaces"]
        .iter()
        .any(|key| args.contains_key(*key))
    {
        true => Some(grants_of(db, &actor.user_id, args).await?),
        false => None,
    };
    let calendar = match args.get("calendar") {
        None | Some(Value::Null) => None,
        Some(value) => Some(access_word(value, "calendar")?),
    };
    let approval = args
        .contains_key("approval")
        .then(|| flag(args, "approval"))
        .transpose()?;
    let notify = args.contains_key("notify").then(|| flag(args, "notify")).transpose()?;
    let mut tx = db.begin().await?;
    if let Some(calendar) = calendar {
        tx.execute(
            "UPDATE integrations SET calendar = ? WHERE id = ?",
            [calendar.as_str(), id],
        )
        .await?;
    }
    if let Some(approval) = approval {
        tx.execute(
            "UPDATE integrations SET approval = ? WHERE id = ?",
            params![i64::from(approval), id],
        )
        .await?;
    }
    if let Some(notify) = notify {
        tx.execute(
            "UPDATE integrations SET notify = ? WHERE id = ?",
            params![i64::from(notify), id],
        )
        .await?;
    }
    if let Some(name) = name {
        tx.execute("UPDATE integrations SET name = ? WHERE id = ?", [name.as_str(), id])
            .await?;
    }
    if let Some(access) = access {
        tx.execute("UPDATE integrations SET access = ? WHERE id = ?", [access.as_str(), id])
            .await?;
        if access == "write" {
            // The person gives more than the client once asked for: its tokens must say so too.
            let scopes = format!("{} {}", crate::tasks::READ, crate::tasks::WRITE);
            for tokens in [
                "UPDATE oauth_tokens SET scopes = ? WHERE integration_id = ?",
                "UPDATE api_tokens SET scopes = ? WHERE id = ?",
            ] {
                tx.execute(tokens, [scopes.as_str(), id]).await?;
            }
        }
    }
    if let Some(grants) = grants {
        tx.execute(
            "UPDATE integrations SET all_spaces = ?, create_spaces = ? WHERE id = ?",
            params![i64::from(grants.all_spaces), i64::from(grants.create_spaces), id],
        )
        .await?;
        if !grants.all_spaces {
            // "As the person themselves" ends with the first space it may not see.
            capped(&mut tx, id).await?;
        }
        write_grants(&mut tx, id, &grants).await?;
    }
    noted(&mut tx, id, &actor.user_id, "permissions_changed", None, None).await?;
    tx.commit().await?;
    Ok(())
}

/// An integration that could do all the person can is from now on one like any other.
pub async fn capped(db: &mut Db, id: &str) -> Result<()> {
    db.execute(
        "UPDATE integrations SET access = 'write' WHERE id = ? AND access = 'full'",
        [id],
    )
    .await?;
    Ok(())
}

/// Whether nothing was taken from the integration: what it may do, and whether it may change things.
pub async fn uncut(db: &mut Db, id: &str) -> Result<Option<bool>> {
    Ok(db
        .query_row(
            "SELECT access, all_spaces FROM integrations WHERE id = ? AND revoked_ms IS NULL",
            [id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .await
        .optional()?
        .filter(|(access, all)| *all != 0 && access != "write")
        .map(|(access, _)| access == "full"))
}

/// Disconnects an integration: its tokens stop working and the tasks it held are free.
pub async fn revoke(db: &mut Db, person: &str, id: &str) -> Result<()> {
    owned(db, person, id).await?;
    let mut tx = db.begin().await?;
    end(&mut tx, id).await?;
    noted(&mut tx, id, person, "disconnected", None, None).await?;
    tx.commit().await?;
    Ok(())
}

/// Ends an integration and every token of it.
pub async fn end(tx: &mut Db, id: &str) -> Result<()> {
    let now = now_ms();
    tx.execute("UPDATE integrations SET revoked_ms = ? WHERE id = ?", params![now, id])
        .await?;
    tx.execute("DELETE FROM oauth_tokens WHERE integration_id = ?", [id])
        .await?;
    tx.execute(
        "UPDATE api_tokens SET revoked_ms = ? WHERE id = ? AND revoked_ms IS NULL",
        params![now, id],
    )
    .await?;
    tx.execute(
        "UPDATE task_work SET agent_id = NULL, claimed_ms = NULL, lease_until_ms = NULL WHERE agent_id = ?",
        [id],
    )
    .await?;
    Ok(())
}

/// The person is no longer in `space` (`board:<id>` for a guest): what they gave there is not given again by itself if
/// they come back.
pub async fn left(db: &mut Db, person: &str, space: &str) -> Result<()> {
    db.execute(
        "DELETE FROM integration_grants WHERE space_id = ? AND integration_id IN \
         (SELECT id FROM integrations WHERE user_id = ?)",
        [space, person],
    )
    .await?;
    Ok(())
}

// A space's policy, and a person's own

/// For each space the person is in: what its owners let integrations do, and what the person does.
pub async fn policies(db: &mut Db, person: &str) -> Result<HashMap<String, (String, String)>> {
    let query = "SELECT v.space_id, COALESCE(p.access, 'write'), COALESCE(mine.access, 'write') FROM \
             (SELECT space_id, space_id AS home FROM space_members WHERE user_id = ?1 \
              UNION SELECT a.space_id, l.space_id FROM list_access a JOIN lists l ON l.id = a.list_id \
              WHERE a.user_id = ?1) v \
         LEFT JOIN space_policy p ON p.space_id = v.home \
         LEFT JOIN person_space_policy mine ON mine.user_id = ?1 AND mine.space_id = v.space_id";
    Ok(db
        .query_map(query, [person], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))
        .await?
        .into_iter()
        .collect())
}

/// A space's `API & MCP access`: its policy, the caller's own, and the caller's integrations that reach it.
pub async fn space_access(db: &mut Db, actor: &Actor, space: &str) -> Result<Value> {
    own_app(actor)?;
    let (_, name, role) = tasks::spaces(db, &actor.user_id)
        .await?
        .into_iter()
        .find(|(id, _, _)| id == space)
        .ok_or(Error::NotFound("space"))?;
    let (policy, mine) = policies(db, &actor.user_id)
        .await?
        .remove(space)
        .ok_or(Error::NotFound("space"))?;
    let query = "SELECT i.id, i.name, i.kind, \
             CASE WHEN EXISTS (SELECT 1 FROM agent_access w WHERE w.user_id = i.eyes AND w.space_id = ?2 \
                 AND w.role <> 'viewer') THEN 'write' ELSE 'read' END, i.last_used_ms \
         FROM integrations i WHERE i.user_id = ?1 AND \
             (EXISTS (SELECT 1 FROM agent_spaces s WHERE s.user_id = i.eyes AND s.space_id = ?2) \
              OR EXISTS (SELECT 1 FROM agent_access a WHERE a.user_id = i.eyes AND a.space_id = ?2)) \
         ORDER BY i.name, i.id";
    let reach = db
        .query_map(query, [actor.user_id.as_str(), space], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?,
                "access": row.get::<_, String>(3)?,
                "last_used_at": row.get::<_, Option<i64>>(4)?.map(tasks::utc),
            }))
        })
        .await?;
    Ok(json!({
        "space_id": space, "name": name, "policy": policy, "mine": mine,
        "can_change_policy": role == tasks::Role::Owner, "integrations": reach,
    }))
}

/// `policy` is for the space's owners and binds everyone in it; `mine` is the caller's own and binds only their
/// integrations.
pub async fn set_space_access(db: &mut Db, actor: &Actor, space: &str, args: &Object) -> Result<()> {
    own_app(actor)?;
    let role = tasks::spaces(db, &actor.user_id)
        .await?
        .into_iter()
        .find(|(id, _, _)| id == space)
        .map(|(_, _, role)| role)
        .ok_or(Error::NotFound("space"))?;
    let policy = args
        .get("policy")
        .map(|value| access_word(value, "policy"))
        .transpose()?;
    let mine = args.get("mine").map(|value| access_word(value, "mine")).transpose()?;
    if policy.is_some() && role != tasks::Role::Owner {
        return Err(Error::Forbidden("only the space's owners set its policy".into()));
    }
    if let Some(access) = policy {
        db.execute(
            "INSERT INTO space_policy (space_id, access, updated_by, updated_ms) VALUES (?, ?, ?, ?) \
             ON CONFLICT(space_id) DO UPDATE SET access = excluded.access, updated_by = excluded.updated_by, \
             updated_ms = excluded.updated_ms",
            params![space, access, actor.user_id, now_ms()],
        )
        .await?;
    }
    if let Some(access) = mine {
        db.execute(
            "INSERT INTO person_space_policy (user_id, space_id, access) VALUES (?, ?, ?) \
             ON CONFLICT(user_id, space_id) DO UPDATE SET access = excluded.access",
            params![actor.user_id, space, access],
        )
        .await?;
    }
    Ok(())
}

// What integrations did

/// Writes down what an integration did: the kind of change and where, never what a task says.
pub async fn noted(
    db: &mut Db,
    id: &str,
    person: &str,
    action: &str,
    list: Option<&str>,
    task: Option<&str>,
) -> Result<()> {
    db.execute(
        "INSERT INTO integration_log (id, integration_id, user_id, action, list_id, task_id, created_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![crate::random::id(), id, person, action, list, task, now_ms()],
    )
    .await?;
    Ok(())
}

/// `noted` for a caller, if it is an integration.
pub async fn did(db: &mut Db, actor: &Actor, action: &str, list: Option<&str>, task: Option<&str>) -> Result<()> {
    match id_of(actor) {
        Some(id) => noted(db, id, &actor.user_id, action, list, task).await,
        None => Ok(()),
    }
}

pub async fn forget_old(db: &mut Db) -> Result<()> {
    let now = now_ms();
    db.execute("DELETE FROM integration_log WHERE created_ms < ?", [now - LOG_MS])
        .await?;
    db.execute("DELETE FROM oauth_codes WHERE expires_ms < ?", [now - 24 * 3600 * 1000])
        .await?;
    Ok(())
}

/// What one of the person's integrations did, newest first.
pub async fn log(db: &mut Db, actor: &Actor, id: &str) -> Result<Value> {
    own_app(actor)?;
    owned(db, &actor.user_id, id).await?;
    // A task's title only while the person still sees the task.
    let query = "SELECT g.action, g.task_id, g.created_ms, \
             (SELECT t.title FROM tasks t JOIN list_access a ON a.list_id = t.list_id AND a.user_id = ?2 \
              WHERE t.id = g.task_id AND t.deleted = 0), \
             (SELECT l.name FROM lists l JOIN list_access a ON a.list_id = l.id AND a.user_id = ?2 \
              WHERE l.id = g.list_id) \
         FROM integration_log g WHERE g.integration_id = ?1 ORDER BY g.created_ms DESC, g.id LIMIT 100";
    let entries = db
        .query_map(query, [id, actor.user_id.as_str()], |row| {
            Ok(json!({
                "action": row.get::<_, String>(0)?,
                "task_id": row.get::<_, Option<String>>(1)?,
                "at": tasks::utc(row.get(2)?),
                "task_title": row.get::<_, Option<String>>(3)?,
                "list_name": row.get::<_, Option<String>>(4)?,
            }))
        })
        .await?;
    Ok(json!({"entries": entries}))
}

/// What integrations did to one task, newest first (for those who see the task).
pub async fn history(db: &mut Db, actor: &Actor, task: &str) -> Result<Value> {
    tasks::get_task(db, actor, task).await?;
    let query = "SELECT g.action, g.created_ms, i.id, i.name FROM integration_log g \
         LEFT JOIN integrations i ON i.id = g.integration_id WHERE g.task_id = ? \
         ORDER BY g.created_ms DESC, g.id LIMIT 100";
    let entries = db
        .query_map(query, [task], |row| {
            Ok(json!({
                "action": row.get::<_, String>(0)?,
                "at": tasks::utc(row.get(1)?),
                "agent_id": row.get::<_, Option<String>>(2)?,
                "agent": row.get::<_, Option<String>>(3)?,
            }))
        })
        .await?;
    Ok(json!({"task_id": task, "history": entries}))
}

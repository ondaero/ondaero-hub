// SPDX-License-Identifier: GPL-3.0-or-later
//! The public inbox accepts plain suggestions. Only the dedicated owner endpoint writes public copy.
use super::{
    Address, Answer, Api, Bytes, HeaderMap, OptionalExtension, Problem, Shared, State, StatusCode, Value, body, digest,
    fail, header, json, missing, now_ms, params, reply, tasks, text,
};
use std::collections::HashMap;

pub(super) const SPACE: &str = "Ondaero Community Ideas";

pub(super) fn inbox(api: &Api) -> Result<(&str, &str), Problem> {
    let cloud = api.hub.cloud().ok_or_else(missing)?;
    let development = super::source(api)?;
    if !cloud.roadmap_auto
        || cloud.ideas_space.is_empty()
        || cloud.ideas_space == development
        || cloud.ideas_list.is_empty()
    {
        return Err(missing());
    }
    Ok((&cloud.ideas_space, &cloud.ideas_list))
}

fn limit() -> Problem {
    Problem::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "try again later")
}

fn submission(headers: &HeaderMap, bytes: &Bytes) -> Result<crate::py::Object, Problem> {
    if bytes.len() > 4096
        || !headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.split(';').next() == Some("application/json"))
        || headers.get("sec-fetch-site").is_some_and(|v| v != "same-origin")
    {
        return Err(Problem::invalid("request", "expected same-origin JSON"));
    }
    body(bytes)
}

pub(super) async fn submit(State(api): Shared, Address(ip): Address, headers: HeaderMap, bytes: Bytes) -> Answer {
    let (space, list) = inbox(&api)?;
    if !api.limits().proposals.take(&ip) {
        return Err(limit());
    }
    let fields = submission(&headers, &bytes)?;
    super::super::ops::only(&fields, &["title", "description", "website"]).map_err(fail(&api))?;
    if fields.get("website").is_some_and(|v| v != "") {
        return Err(Problem::invalid("website", "leave blank"));
    }
    let title = text(&fields, "title", 90)?;
    let description = text(&fields, "description", 360)?;
    if title.contains('\n') || title.chars().count() < 3 || description.chars().count() < 10 {
        return Err(Problem::invalid("idea", "give a short title and explain the idea"));
    }
    let fingerprint = digest(&json!([list, title.to_lowercase(), description.to_lowercase()]).to_string());
    let mut db = api.hub.db().await?;
    let mut tx = db.begin().await?;
    // Lock the configured list and space to prevent a concurrent rename, move or deletion.
    let sql = format!(
        "SELECT l.id FROM lists l JOIN spaces s ON s.id=l.space_id
        WHERE l.id=? AND s.id=? AND s.name=? AND l.deleted=0 AND EXISTS
        (SELECT 1 FROM space_members m WHERE m.space_id=s.id AND m.role='owner'){}",
        tx.for_update()
    );
    tx.query_row(&sql, [list, space, SPACE], |r| r.get::<_, String>(0))
        .await
        .optional()?
        .ok_or_else(missing)?;
    let now = now_ms();
    let duplicate: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM roadmap_ideas WHERE fingerprint=? AND created_ms>=?",
            params![fingerprint, now - 600_000],
            |r| r.get(0),
        )
        .await?;
    if duplicate == 0 {
        let task = tasks::receive_idea(&mut tx, space, list, title, description)
            .await
            .map_err(fail(&api))?;
        tx.execute(
            "INSERT INTO roadmap_ideas(task_id,fingerprint,created_ms) VALUES(?,?,?)",
            params![task.id, fingerprint, now],
        )
        .await?;
        tx.commit().await?;
        api.hub.task_changed(&mut db, &tasks::Changed::of(None, task, "")).await;
    } else {
        tx.commit().await?;
    }
    Ok(reply(StatusCode::ACCEPTED, &json!({"queued":true})))
}

// A random key per browser, independent of account, IP and device credentials.
pub(super) fn visitor(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-roadmap-voter")?
        .to_str()
        .ok()
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|s| digest(&format!("roadmap-v1:{s}")))
}

use tasks::idea_stage;

fn development_stage(done: i64, column: Option<String>, columns: String) -> &'static str {
    if done == 0
        && column.is_some()
        && crate::work::column_for(&tasks::columns_of_text(Some(columns.clone())), "blocked") == column
    {
        return "blocked";
    }
    super::status(done != 0, column, columns)
}

async fn published(api: &Api, space: &str, list: &str) -> Result<Vec<Value>, Problem> {
    Ok(api
        .hub
        .db()
        .await?
        .query_map(
            "SELECT c.headline,c.description,c.platforms,c.area,c.public_id,c.updated_ms,t.done,t.column_id,l.columns,link.development_id,d.done,d.column_id,dl.columns
         FROM roadmap_cards c JOIN roadmap_ideas i ON i.task_id=c.task_id
         JOIN tasks t ON t.id=c.task_id AND t.list_id=c.list_id AND t.space_id=c.space_id
         JOIN lists l ON l.id=t.list_id AND l.space_id=t.space_id JOIN spaces s ON s.id=t.space_id
         LEFT JOIN roadmap_development link ON link.idea_id=t.id
         LEFT JOIN tasks d ON d.id=link.development_id AND d.deleted=0 AND d.space_id=?
         LEFT JOIN lists dl ON dl.id=d.list_id AND dl.space_id=d.space_id AND dl.deleted=0
            AND EXISTS (SELECT 1 FROM spaces ds WHERE ds.id=dl.space_id AND ds.name=?)
         WHERE s.id=? AND s.name=? AND l.id=? AND l.deleted=0 AND t.deleted=0
         ORDER BY c.updated_ms DESC,c.public_id",
            [super::source(api)?, super::SPACE, space, SPACE, list],
            |r| {
                let mut card = super::fields(r)?;
                let column = r.get::<_, Option<String>>(7)?;
                let columns = tasks::columns_of_text(r.get(8)?);
                let stage = if let Some(cols) = r.get::<_, Option<String>>(12)? {
                    development_stage(r.get(10)?,r.get(11)?,cols)
                } else if r.get::<_,Option<String>>(9)?.is_some() {
                    "approved"
                } else if r.get::<_, i64>(6)? != 0 {
                    "released"
                } else {
                    columns
                        .iter()
                        .find(|c| Some(&c.id) == column.as_ref())
                        .map_or("approved", |c| idea_stage(&c.name))
                };
                card["status"] = json!(stage);
                card["id"] = json!(r.get::<_, String>(4)?);
                card["updated_ms"] = json!(r.get::<_, i64>(5)? / 86_400_000 * 86_400_000);
                Ok(card)
            },
        )
        .await?)
}

fn totals(row: &crate::db::Row) -> crate::db::Result<Value> {
    Ok(
        json!({"up":row.get::<_,i64>(0)?,"down":row.get::<_,i64>(1)?,"mine":row.get::<_,Option<i64>>(2)?.unwrap_or_default()}),
    )
}
const COUNTS: &str = "SELECT COUNT(CASE WHEN choice=1 THEN 1 END), COUNT(CASE WHEN choice=-1 THEN 1 END),
    MAX(CASE WHEN voter=? THEN choice END)";

/// Device-only. Resolve the task association here, never in the anonymous feed.
/// An unpublished submission is null, distinct from an approved card with no votes.
pub(super) async fn list_votes(
    State(api): Shared,
    headers: HeaderMap,
    super::Path(list): super::Path<String>,
) -> Answer {
    let who = super::actor(&api, &headers, super::Door::Rest).await?;
    super::agents::own_app(&who).map_err(fail(&api))?;
    let (ideas, board) = inbox(&api)?;
    let community = list == board;
    let (space, name) = if community {
        (ideas, SPACE)
    } else {
        (super::source(&api)?, super::SPACE)
    };
    let salt = super::roadmap_salt(&api).await?;
    let mut db = api.hub.db().await?;
    let rows = db
        .query_map(
            "SELECT t.id,i.task_id,c.public_id,l.columns,d.development_id FROM lists l JOIN spaces s ON s.id=l.space_id
         JOIN list_access a ON a.list_id=l.id
         LEFT JOIN tasks t ON t.list_id=l.id AND t.space_id=s.id AND t.deleted=0
         LEFT JOIN roadmap_ideas i ON i.task_id=t.id
         LEFT JOIN roadmap_development d ON d.development_id=t.id
         LEFT JOIN roadmap_cards c ON c.task_id=t.id AND c.list_id=l.id AND c.space_id=s.id
         WHERE l.id=? AND l.deleted=0 AND s.id=? AND s.name=? AND a.user_id=?",
            [&list, space, name, &who.eyes],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?.is_some(),
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?.is_some(),
                ))
            },
        )
        .await?;
    let first = rows.first().ok_or_else(missing)?;
    let mut result = json!({"community":community});
    if community {
        let columns = tasks::columns_of_text(first.3.clone());
        let stages: HashMap<_, _> = columns.iter().map(|c| (&c.id, idea_stage(&c.name))).collect();
        result["idea_stages"] = json!(stages);
    }
    let counts: HashMap<String, Value> = db
        .query_map(
            "SELECT card_id, COUNT(CASE WHEN choice=1 THEN 1 END), COUNT(CASE WHEN choice=-1 THEN 1 END)
         FROM roadmap_votes GROUP BY card_id",
            (),
            |r| Ok((r.get(0)?, json!({"up":r.get::<_,i64>(1)?,"down":r.get::<_,i64>(2)?}))),
        )
        .await?
        .into_iter()
        .collect();
    let mut votes = serde_json::Map::new();
    let mut links = serde_json::Map::new();
    // Only signed-in readers of both lists may navigate across the association.
    let related = db
        .query_map(
            "SELECT i.id, d.id, d.list_id, c.public_id, d.done,d.column_id,l.columns
         FROM roadmap_development x JOIN tasks i ON i.id=x.idea_id AND i.deleted=0
         JOIN roadmap_cards c ON c.task_id=i.id AND c.list_id=i.list_id AND c.space_id=i.space_id
         JOIN tasks d ON d.id=x.development_id AND d.deleted=0
         JOIN lists l ON l.id=d.list_id AND l.space_id=d.space_id
         JOIN list_access a ON a.list_id=d.list_id JOIN list_access b ON b.list_id=i.list_id AND b.user_id=a.user_id
         JOIN spaces ds ON ds.id=d.space_id JOIN spaces cs ON cs.id=i.space_id
         WHERE a.user_id=? AND d.space_id=? AND ds.name=? AND i.space_id=? AND cs.name=? AND i.list_id=?
            AND (d.list_id=? OR i.list_id=?)",
            [
                who.eyes.as_str(),
                super::source(&api)?,
                super::SPACE,
                ideas,
                SPACE,
                board,
                &list,
                &list,
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    development_stage(r.get(4)?, r.get(5)?, r.get(6)?),
                ))
            },
        )
        .await?;
    for (idea, development, destination, public, stage) in related {
        let (key, target, board_id) = if community {
            (idea, development, destination)
        } else {
            (development, idea, board.to_owned())
        };
        votes.insert(
            key.clone(),
            counts.get(&public).cloned().unwrap_or_else(|| json!({"up":0,"down":0})),
        );
        links.insert(key, json!({"task_id":target,"list_id":board_id,"status":stage}));
    }
    if !links.is_empty() {
        result["links"] = Value::Object(links);
    }
    for (task, submitted, approved, _, linked) in rows {
        let Some(task) = task else { continue };
        if submitted != community || linked {
            continue;
        }
        let id = if community {
            approved
        } else {
            Some(super::automatic_id(salt, space, &task))
        };
        let value = id.map_or(Value::Null, |id| {
            counts.get(&id).cloned().unwrap_or_else(|| json!({"up":0,"down":0}))
        });
        votes.insert(task, value);
    }
    result["votes"] = Value::Object(votes);
    let mut response = reply(StatusCode::OK, &result);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

pub(super) async fn decorate(api: &Api, page: &mut Value, first: bool, voter: Option<String>) -> Result<(), Problem> {
    let Ok((space, list)) = inbox(api) else { return Ok(()) };
    if first {
        page["ideas"] = json!(published(api, space, list).await?);
    }
    let counts: HashMap<String, Value> = api
        .hub
        .db()
        .await?
        .query_map(
            &format!("{COUNTS},card_id FROM roadmap_votes GROUP BY card_id"),
            [voter.unwrap_or_default()],
            |r| Ok((r.get(3)?, totals(r)?)),
        )
        .await?
        .into_iter()
        .collect();
    for key in ["cards", "ideas"] {
        if let Some(items) = page.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                item["votes"] = counts
                    .get(item["id"].as_str().unwrap_or_default())
                    .cloned()
                    .unwrap_or_else(|| json!({"up":0,"down":0,"mine":0}));
            }
        }
    }
    Ok(())
}

pub(super) async fn public_snapshot(api: &Api) -> Result<Value, Problem> {
    let mut data = super::snapshot(api, "", "", "", 0, usize::MAX).await?;
    decorate(api, &mut data, true, None).await?;
    Ok(data)
}

pub(super) async fn vote(State(api): Shared, Address(ip): Address, headers: HeaderMap, bytes: Bytes) -> Answer {
    inbox(&api)?;
    if !api.limits().votes.take(&ip) {
        return Err(limit());
    }
    let voter = visitor(&headers).ok_or_else(|| Problem::invalid("voter", "missing browser key"))?;
    let fields = submission(&headers, &bytes)?;
    super::super::ops::only(&fields, &["id", "choice"]).map_err(fail(&api))?;
    let id = text(&fields, "id", 16)?;
    let choice = fields
        .get("choice")
        .and_then(Value::as_i64)
        .filter(|n| (-1..=1).contains(n))
        .ok_or_else(|| Problem::invalid("choice", "expected -1, 0 or 1"))?;
    let live = public_snapshot(&api).await?;
    if !["cards", "ideas"]
        .iter()
        .any(|k| live[*k].as_array().is_some_and(|a| a.iter().any(|c| c["id"] == id)))
    {
        return Err(missing());
    }
    let mut db = api.hub.db().await?;
    let mut tx = db.begin().await?;
    if choice == 0 {
        tx.execute("DELETE FROM roadmap_votes WHERE card_id=? AND voter=?", [id, &voter])
            .await?;
    } else {
        tx.execute(
            "INSERT INTO roadmap_votes(card_id,voter,choice) VALUES(?,?,?)
            ON CONFLICT(card_id,voter) DO UPDATE SET choice=excluded.choice",
            params![id, voter, choice],
        )
        .await?;
    }
    let result = tx
        .query_row(
            &format!("{COUNTS} FROM roadmap_votes WHERE card_id=?"),
            [&voter, id],
            totals,
        )
        .await?;
    tx.commit().await?;
    Ok(reply(StatusCode::OK, &result))
}

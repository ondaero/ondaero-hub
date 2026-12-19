// SPDX-License-Identifier: GPL-3.0-or-later
//! The work on a task beside the task itself: its priority and acceptance criteria, the agent that holds it and until
//! when, what blocks it, its links and test reports; and a space in numbers.
//!
//! It is kept apart from `tasks`, so the devices' sync is as it was.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use crate::agents::{id_of, lists_view};
use crate::db::{Db, OptionalExtension};
use crate::params;
use crate::py::{self, Object};
use crate::store::now_ms;
use crate::tasks::{self, Actor, Clock, Error, Result, Task, invalid};

pub const TEXT_MAX: usize = 4000;
const LINKS_MAX: i64 = 50;
const REPORTS_MAX: i64 = 200;
const LEASE_MINUTES: i64 = 60;
pub const LEASE_MINUTES_MAX: i64 = 24 * 60;

#[derive(Clone, Debug, Default)]
pub struct Work {
    pub priority: Option<i64>,
    pub acceptance: String,
    /// The agent's id and name.
    pub agent: Option<(String, String)>,
    pub claimed_ms: Option<i64>,
    pub lease_until_ms: Option<i64>,
    pub blocked: Option<String>,
}

impl Work {
    /// Who holds it now: given to them by a person (no end), or taken by them and the time is not over.
    pub fn holder(&self) -> Option<&(String, String)> {
        self.agent
            .as_ref()
            .filter(|_| self.lease_until_ms.is_none_or(|until| until > now_ms()))
    }

    pub fn wire(&self) -> Value {
        let held = self.holder();
        json!({
            "priority": self.priority.map(|priority| format!("P{priority}")),
            "acceptance": self.acceptance,
            "agent": held.map(|(id, name)| json!({"id": id, "name": name})),
            "claimed_at": self.claimed_ms.filter(|_| held.is_some()).map(tasks::utc),
            "lease_until": self.lease_until_ms.filter(|_| held.is_some()).map(tasks::utc),
            "blocked": self.blocked,
        })
    }
}

/// The work on the tasks these eyes see (on one of them when `task` is given).
pub async fn of(db: &mut Db, eyes: &str, task: Option<&str>) -> Result<HashMap<String, Work>> {
    let mut query = format!(
        "SELECT w.task_id, w.priority, w.acceptance, w.agent_id, i.name, w.claimed_ms, w.lease_until_ms, w.blocked \
         FROM task_work w JOIN tasks t ON t.id = w.task_id AND t.deleted = 0 \
         JOIN {} a ON a.list_id = t.list_id LEFT JOIN integrations i ON i.id = w.agent_id WHERE a.user_id = ?",
        lists_view(eyes)
    );
    let mut args = params![eyes];
    if let Some(task) = task {
        query += " AND w.task_id = ?";
        args.extend(params![task]);
    }
    Ok(db
        .query_map(&query, args, |row| {
            let agent: Option<String> = row.get(3)?;
            let name: Option<String> = row.get(4)?;
            Ok((
                row.get::<_, String>(0)?,
                Work {
                    priority: row.get(1)?,
                    acceptance: row.get(2)?,
                    agent: agent.map(|id| (id, name.unwrap_or_default())),
                    claimed_ms: row.get(5)?,
                    lease_until_ms: row.get(6)?,
                    blocked: row.get(7)?,
                },
            ))
        })
        .await?
        .into_iter()
        .collect())
}

/// A task's links and test reports.
pub async fn evidence(db: &mut Db, task: &str) -> Result<(Vec<Value>, Vec<Value>)> {
    let query = "SELECT l.id, l.kind, l.url, l.title, l.created_ms, i.name FROM task_links l \
         LEFT JOIN integrations i ON i.id = l.integration_id WHERE l.task_id = ? ORDER BY l.created_ms, l.id";
    let links = db
        .query_map(query, [task], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "kind": row.get::<_, String>(1)?,
                "url": row.get::<_, String>(2)?,
                "title": row.get::<_, String>(3)?,
                "created_at": tasks::utc(row.get(4)?),
                "agent": row.get::<_, Option<String>>(5)?,
            }))
        })
        .await?;
    let query = "SELECT r.id, r.outcome, r.summary, r.created_ms, i.name FROM task_reports r \
         LEFT JOIN integrations i ON i.id = r.integration_id WHERE r.task_id = ? ORDER BY r.created_ms, r.id";
    let reports = db
        .query_map(query, [task], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "outcome": row.get::<_, String>(1)?,
                "summary": row.get::<_, String>(2)?,
                "created_at": tasks::utc(row.get(3)?),
                "agent": row.get::<_, Option<String>>(4)?,
            }))
        })
        .await?;
    Ok((links, reports))
}

pub fn priority_of(value: &Value) -> Result<Option<i64>> {
    match value.as_str().map(str::to_ascii_uppercase).as_deref() {
        None if value.is_null() => Ok(None),
        Some("P0") => Ok(Some(0)),
        Some("P1") => Ok(Some(1)),
        Some("P2") => Ok(Some(2)),
        Some("P3") => Ok(Some(3)),
        _ => Err(invalid("priority", "P0, P1, P2, P3 or null")),
    }
}

/// The task, if the caller may change it.
pub async fn changeable(db: &mut Db, actor: &Actor, id: &str) -> Result<Task> {
    let task = tasks::get_task(db, actor, id).await?;
    tasks::write_board(db, actor, &task.list_id).await?;
    Ok(task)
}

/// Refused while another agent holds the task; a person is never held back.
pub async fn not_anothers(db: &mut Db, actor: &Actor, task: &str) -> Result<()> {
    let Some(me) = id_of(actor) else {
        return Ok(());
    };
    match of(db, &actor.eyes, Some(task)).await?.get(task).and_then(Work::holder) {
        Some((id, name)) if id != me => Err(Error::Forbidden(format!(
            "another agent ({name}) is on this task: agree with them or take another"
        ))),
        _ => Ok(()),
    }
}

/// Priority, acceptance criteria and the agent a task is for (`agent_id`; null frees it). Fields left out stay.
pub async fn set_details(db: &mut Db, actor: &Actor, id: &str, args: &Object) -> Result<Task> {
    let task = changeable(db, actor, id).await?;
    let priority = args.get("priority").map(priority_of).transpose()?;
    let acceptance = match args.get("acceptance") {
        None => None,
        Some(Value::Null) => Some(String::new()),
        Some(Value::String(text)) if text.chars().count() <= TEXT_MAX => Some(text.trim().to_string()),
        Some(_) => {
            return Err(invalid("acceptance", format!("text of at most {TEXT_MAX} characters")));
        }
    };
    let agent = match args.get("agent_id") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(agent)) => {
            // Only an agent that may change this very board.
            let able = db
                .query_row(
                    "SELECT 1 FROM agent_access a JOIN integrations i ON i.eyes = a.user_id \
                     WHERE i.id = ? AND a.list_id = ? AND a.role <> 'viewer'",
                    [agent.as_str(), task.list_id.as_str()],
                    |row| row.get::<_, i64>(0),
                )
                .await
                .optional()?;
            if able.is_none() {
                return Err(invalid(
                    "agent_id",
                    "no agent with this id may change this board (see list_agents)",
                ));
            }
            Some(Some(agent.clone()))
        }
        Some(_) => return Err(invalid("agent_id", "an agent's id, or null")),
    };
    let mut tx = db.begin().await?;
    let now = now_ms();
    tx.execute(
        "INSERT INTO task_work (task_id, acceptance, updated_ms) VALUES (?, '', ?) ON CONFLICT(task_id) DO NOTHING",
        params![id, now],
    )
    .await?;
    if let Some(priority) = priority {
        tx.execute(
            "UPDATE task_work SET priority = ?, updated_ms = ? WHERE task_id = ?",
            params![priority, now, id],
        )
        .await?;
    }
    if let Some(acceptance) = acceptance {
        tx.execute(
            "UPDATE task_work SET acceptance = ?, updated_ms = ? WHERE task_id = ?",
            params![acceptance, now, id],
        )
        .await?;
    }
    if let Some(agent) = agent {
        // An agent may hand on only what is free or its own; a person may always.
        let me = id_of(actor);
        // What an agent hands out, to itself too, ends by itself; only a person assigns for good.
        let until = (me.is_some() && agent.is_some()).then_some(now + LEASE_MINUTES_MAX * 60_000);
        let given = tx
            .execute(
                "UPDATE task_work SET agent_id = ?1, claimed_ms = NULL, lease_until_ms = ?6, updated_ms = ?2 \
                 WHERE task_id = ?3 AND (?4 = 1 OR agent_id IS NULL OR agent_id = ?5 OR lease_until_ms <= ?2)",
                params![agent, now, id, i64::from(me.is_none()), me.unwrap_or_default(), until],
            )
            .await?;
        if given == 0 {
            return Err(Error::Forbidden("another agent is on this task".into()));
        }
    }
    tx.commit().await?;
    Ok(task)
}

/// An agent takes a task for a while, or keeps the one it has for longer. Of two at once exactly one gets it: the row
/// changes only if the task is free, the agent's own, or its holder's time is over.
pub async fn claim(db: &mut Db, actor: &Actor, id: &str, minutes: Option<i64>) -> Result<Task> {
    let Some(me) = id_of(actor).map(str::to_string) else {
        return Err(Error::Forbidden("a person assigns tasks; agents claim them".into()));
    };
    let minutes = minutes.unwrap_or(LEASE_MINUTES);
    if !(1..=LEASE_MINUTES_MAX).contains(&minutes) {
        return Err(invalid("lease_minutes", format!("from 1 to {LEASE_MINUTES_MAX}")));
    }
    let task = changeable(db, actor, id).await?;
    if task.done {
        return Err(invalid("task_id", "the task is done"));
    }
    let now = now_ms();
    let taken = db
        .execute(
            "INSERT INTO task_work (task_id, acceptance, agent_id, claimed_ms, lease_until_ms, updated_ms) \
             VALUES (?, '', ?, ?, ?, ?) ON CONFLICT(task_id) DO UPDATE SET agent_id = excluded.agent_id, \
             claimed_ms = CASE WHEN task_work.agent_id = excluded.agent_id AND task_work.claimed_ms IS NOT NULL \
                 THEN task_work.claimed_ms ELSE excluded.claimed_ms END, \
             lease_until_ms = excluded.lease_until_ms, updated_ms = excluded.updated_ms \
             WHERE task_work.agent_id IS NULL OR task_work.agent_id = excluded.agent_id \
                 OR task_work.lease_until_ms <= excluded.updated_ms",
            params![id, me, now, now + minutes * 60_000, now],
        )
        .await?;
    if taken == 0 {
        let held = of(db, &actor.eyes, Some(id)).await?.remove(id).unwrap_or_default();
        let name = held.agent.map_or("another agent".to_string(), |(_, name)| name);
        return Err(Error::Forbidden(format!("{name} already has this task: take another")));
    }
    Ok(task)
}

/// The agent gives its task back.
pub async fn release(db: &mut Db, actor: &Actor, id: &str) -> Result<Task> {
    let task = changeable(db, actor, id).await?;
    not_anothers(db, actor, id).await?;
    let me = id_of(actor);
    db.execute(
        "UPDATE task_work SET agent_id = NULL, claimed_ms = NULL, lease_until_ms = NULL, updated_ms = ?1 \
         WHERE task_id = ?2 AND (?3 = 1 OR agent_id = ?4 OR lease_until_ms <= ?1)",
        params![now_ms(), id, i64::from(me.is_none()), me.unwrap_or_default()],
    )
    .await?;
    Ok(task)
}

pub async fn set_blocked(db: &mut Db, id: &str, reason: Option<&str>) -> Result<()> {
    db.execute(
        "INSERT INTO task_work (task_id, acceptance, blocked, updated_ms) VALUES (?, '', ?, ?) \
         ON CONFLICT(task_id) DO UPDATE SET blocked = excluded.blocked, updated_ms = excluded.updated_ms",
        params![id, reason, now_ms()],
    )
    .await?;
    Ok(())
}

pub const STATUSES: [&str; 7] = ["backlog", "todo", "in_progress", "review", "testing", "blocked", "done"];

/// The board column that stands for a status, by its name in English or Russian.
pub fn column_for(columns: &[tasks::Column], status: &str) -> Option<String> {
    let names: &[&str] = match status {
        "backlog" => &["backlog", "бэклог", "идеи"],
        "todo" => &[
            "to do",
            "todo",
            "к выполнению",
            "нужно сделать",
            "сделать",
            "запланировано",
        ],
        "in_progress" => &["in progress", "doing", "в работе", "в процессе"],
        "review" => &["review", "in review", "ревью", "на проверке", "проверка"],
        "testing" => &["testing", "test", "qa", "тестирование", "тесты"],
        "blocked" => &["blocked", "заблокировано", "блокер"],
        "done" => &["done", "готово", "сделано", "выполнено"],
        _ => return None,
    };
    columns
        .iter()
        .find(|column| {
            let name = column.name.to_lowercase().replace(['_', '-'], " ");
            names.contains(&name.trim())
        })
        .map(|column| column.id.clone())
}

pub async fn add_link(db: &mut Db, actor: &Actor, id: &str, kind: &str, url: &str, title: &str) -> Result<Task> {
    let task = changeable(db, actor, id).await?;
    if !["issue", "pull_request", "commit", "document", "other"].contains(&kind) {
        return Err(invalid("kind", "issue, pull_request, commit, document or other"));
    }
    // The apps show it as a link, so only web addresses, and none that hides where it goes behind a user name.
    let parsed = url::Url::parse(url.trim()).map_err(|_| invalid("url", "a web address"))?;
    if !matches!(parsed.scheme(), "https" | "http")
        || parsed.as_str().len() > 1000
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(invalid("url", "an http(s) address of at most 1000 characters"));
    }
    let mut tx = db.begin().await?;
    room(&mut tx, "task_links", id, LINKS_MAX).await?;
    tx.execute(
        "INSERT INTO task_links (id, task_id, kind, url, title, created_by, integration_id, created_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(task_id, url) DO UPDATE SET title = excluded.title, kind = excluded.kind",
        params![
            crate::random::id(),
            id,
            kind,
            parsed.as_str(),
            py::clean(title, 200),
            actor.user_id,
            id_of(actor),
            now_ms()
        ],
    )
    .await?;
    tx.commit().await?;
    Ok(task)
}

async fn room(tx: &mut Db, table: &str, task: &str, most: i64) -> Result<()> {
    tx.exclusive(&format!("{table}:{task}")).await?;
    let count: i64 = tx
        .query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE task_id = ?"),
            [task],
            |row| row.get(0),
        )
        .await?;
    if count >= most {
        return Err(invalid("task_id", format!("a task keeps at most {most} of these")));
    }
    Ok(())
}

pub async fn add_report(db: &mut Db, actor: &Actor, id: &str, outcome: &str, summary: &str) -> Result<Task> {
    let task = changeable(db, actor, id).await?;
    if !["passed", "failed", "partial"].contains(&outcome) {
        return Err(invalid("outcome", "passed, failed or partial"));
    }
    if summary.trim().is_empty() || summary.chars().count() > TEXT_MAX {
        return Err(invalid("summary", format!("from 1 to {TEXT_MAX} characters")));
    }
    let mut tx = db.begin().await?;
    room(&mut tx, "task_reports", id, REPORTS_MAX).await?;
    tx.execute(
        "INSERT INTO task_reports (id, task_id, outcome, summary, created_by, integration_id, created_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            crate::random::id(),
            id,
            outcome,
            summary.trim(),
            actor.user_id,
            id_of(actor),
            now_ms()
        ],
    )
    .await?;
    tx.commit().await?;
    Ok(task)
}

/// The agents that may change something the caller sees: whom a task can be given.
pub async fn agents(db: &mut Db, actor: &Actor) -> Result<Value> {
    let query = format!(
        "SELECT i.id, i.name, i.user_id, u.name, a.list_id FROM agent_access a \
         JOIN integrations i ON i.eyes = a.user_id JOIN users u ON u.id = i.user_id \
         JOIN {} mine ON mine.list_id = a.list_id WHERE mine.user_id = ? AND a.role <> 'viewer' \
         ORDER BY i.created_ms, i.id",
        lists_view(&actor.eyes)
    );
    let rows: Vec<(String, String, String, String, String)> = db
        .query_map(&query, [&actor.eyes], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })
        .await?;
    let mut found: Vec<Value> = Vec::new();
    for (id, name, person, person_name, list) in rows {
        if let Some(agent) = found.last_mut()
            && agent["id"] == id.as_str()
            && let Some(lists) = agent["list_ids"].as_array_mut()
        {
            lists.push(json!(list));
            continue;
        }
        found.push(json!({
            "id": id, "name": name, "me": id_of(actor) == Some(id.as_str()), "person_id": person,
            "person": person_name, "list_ids": [list],
        }));
    }
    Ok(json!({"agents": found}))
}

// A space in numbers

#[derive(Default)]
struct Sum {
    total: usize,
    done: usize,
    blocked: usize,
    urgent: usize,
}

impl Sum {
    fn add(&mut self, task: &Task, work: &Work) {
        self.total += 1;
        self.done += usize::from(task.done);
        self.blocked += usize::from(!task.done && work.blocked.is_some());
        self.urgent += usize::from(!task.done && work.priority.is_some_and(|priority| priority <= 1));
    }

    fn wire(&self, name: &str) -> Value {
        json!({"name": name, "total": self.total, "done": self.done, "blocked": self.blocked,
               "open_p0_p1": self.urgent, "percent": (self.done * 100).checked_div(self.total)})
    }
}

/// A task belongs to a release by its tag: `release:1.0`.
const RELEASE: &str = "release:";
const DAYS: i64 = 30;
const RECENT: usize = 15;

/// Counted from the tasks the caller sees there. A release is ready when it has tasks, none of them is blocked and no
/// P0 or P1 is open.
pub async fn statistics(db: &mut Db, actor: &Actor, clock: &Clock, space: &str) -> Result<Value> {
    let (_, name, _) = tasks::spaces(db, &actor.eyes)
        .await?
        .into_iter()
        .find(|(id, _, _)| id == space)
        .ok_or(Error::NotFound("space"))?;
    let work = of(db, &actor.eyes, None).await?;
    let nothing = Work::default();
    let mut seen: Vec<Task> = tasks::tasks_of(db, &actor.eyes)
        .await?
        .into_iter()
        .filter(|task| task.space_id == space)
        .collect();
    let today = clock.today();
    let mut by_day: BTreeMap<String, usize> = (0..DAYS)
        .filter_map(|back| today.checked_sub(jiff::Span::new().days(back)).ok())
        .map(|day| (day.to_string(), 0))
        .collect();
    let today = today.to_string();
    let (mut all, mut overdue) = (Sum::default(), 0);
    let mut boards: HashMap<&str, Sum> = HashMap::new();
    let mut releases: BTreeMap<String, Sum> = BTreeMap::new();
    let mut priorities: BTreeMap<String, Sum> = BTreeMap::new();
    let mut agents: BTreeMap<(String, String), Sum> = BTreeMap::new();
    for task in &seen {
        let work = work.get(&task.id).unwrap_or(&nothing);
        all.add(task, work);
        overdue += usize::from(!task.done && task.due_date.as_ref().is_some_and(|due| *due < today));
        boards.entry(&task.list_id).or_default().add(task, work);
        for tag in &task.tags {
            if let Some(release) = tag.to_lowercase().strip_prefix(RELEASE) {
                releases.entry(release.trim().to_string()).or_default().add(task, work);
            }
        }
        let priority = work
            .priority
            .map_or("none".to_string(), |priority| format!("P{priority}"));
        priorities.entry(priority).or_default().add(task, work);
        if let Some(agent) = &work.agent {
            agents.entry(agent.clone()).or_default().add(task, work);
        }
        if let Some((day, _)) = task.done_at_ms.filter(|_| task.done).and_then(|at| clock.split(at))
            && let Some(count) = by_day.get_mut(&day)
        {
            *count += 1;
        }
    }
    let boards: Vec<Value> = tasks::lists_of(db, &actor.eyes)
        .await?
        .iter()
        .filter(|list| list.space_id == space)
        .map(|list| {
            let mut sum = boards.remove(list.id.as_str()).unwrap_or_default().wire(&list.name);
            sum["id"] = json!(list.id);
            sum
        })
        .collect();
    let releases: Vec<Value> = releases
        .iter()
        .map(|(name, sum)| {
            let mut value = sum.wire(name);
            value["ready"] = json!(sum.total > 0 && sum.blocked == 0 && sum.urgent == 0);
            value
        })
        .collect();
    let agents: Vec<Value> = agents
        .iter()
        .map(|((id, name), sum)| {
            let mut value = sum.wire(name);
            value["id"] = json!(id);
            value
        })
        .collect();
    let totals = json!({"total": all.total, "done": all.done, "active": all.total - all.done, "overdue": overdue,
                        "blocked": all.blocked});
    seen.sort_by_key(|task| std::cmp::Reverse(task.updated_ms));
    Ok(json!({
        "space": {"id": space, "name": name},
        "today": today,
        "tasks": totals,
        "boards": boards,
        "releases": releases,
        "priorities": priorities.iter().map(|(name, sum)| sum.wire(name)).collect::<Vec<_>>(),
        "agents": agents,
        "completed_by_day": by_day.iter().map(|(day, done)| json!({"date": day, "done": done})).collect::<Vec<_>>(),
        "recent": seen.iter().take(RECENT).map(|task| json!({
            "id": task.id, "title": task.title, "list_id": task.list_id, "done": task.done,
            "updated_at": tasks::utc(task.updated_ms),
        })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_finds_its_column() {
        let columns: Vec<tasks::Column> = ["Backlog", "To Do", "In Progress", "Тестирование", "Done"]
            .iter()
            .enumerate()
            .map(|(id, name)| tasks::Column {
                id: id.to_string(),
                name: name.to_string(),
            })
            .collect();
        let at = |status: &str| column_for(&columns, status);
        assert_eq!(at("todo").as_deref(), Some("1"));
        assert_eq!(at("in_progress").as_deref(), Some("2"));
        assert_eq!(at("testing").as_deref(), Some("3"));
        assert_eq!(at("review"), None);
    }
}

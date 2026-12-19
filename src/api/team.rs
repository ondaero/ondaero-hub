// SPDX-License-Identifier: GPL-3.0-or-later
//! How a team is doing, in one answer: who has what, what is late, what was done and said lately. Only of a space (or
//! a board, as its guest) the caller is in, and only what they see there.

use crate::db::Db;
use crate::params;
use serde_json::{Value, json};

use crate::py;
use crate::tasks::{self, Actor, Clock, Error, Result, Task, invalid};

/// How many days back it looks unless told.
const DAYS: i64 = 7;
const DAYS_MAX: i64 = 90;
/// At most this many tasks or comments in each of its lists (the counts count all).
const SHOWN: usize = 20;
const TEXT: usize = 300;

/// What one person, one list or the whole space has.
#[derive(Default)]
struct Count {
    open: usize,
    overdue: usize,
    due_soon: usize,
    done: usize,
}

impl Count {
    fn add(&mut self, task: &Seen) {
        self.open += usize::from(!task.task.done);
        self.overdue += usize::from(task.overdue);
        self.due_soon += usize::from(task.due_soon);
        self.done += usize::from(task.done_lately);
    }

    fn wire(&self) -> Value {
        json!({"open": self.open, "overdue": self.overdue, "due_in_7_days": self.due_soon, "done": self.done})
    }
}

struct Seen {
    task: Task,
    overdue: bool,
    due_soon: bool,
    done_lately: bool,
}

fn brief(task: &Task) -> Value {
    json!({
        "id": task.id, "title": task.title, "list_id": task.list_id, "assignee_ids": task.assignees,
        "due": task.due_date, "done_at": task.done_at_ms.map(tasks::utc),
    })
}

fn shown<'a>(tasks: impl Iterator<Item = &'a Seen>) -> Vec<Value> {
    tasks.take(SHOWN).map(|seen| brief(&seen.task)).collect()
}

/// The team's overview over the last `days` days (today included).
pub async fn overview(db: &mut Db, actor: &Actor, clock: &Clock, space: &str, days: Option<i64>) -> Result<Value> {
    let days = days.unwrap_or(DAYS);
    if !(1..=DAYS_MAX).contains(&days) {
        return Err(invalid("days", format!("from 1 to {DAYS_MAX}")));
    }
    let (_, name, role) = tasks::spaces(db, &actor.eyes)
        .await?
        .into_iter()
        .find(|(id, _, _)| id == space)
        .ok_or(Error::NotFound("space"))?;
    let today = clock.today();
    let day = |offset: i64| {
        today
            .checked_add(jiff::Span::new().days(offset))
            .map_or_else(|_| today.to_string(), |date| date.to_string())
    };
    let (since, soon, today) = (day(1 - days), day(6), day(0));
    let since_ms = clock.moment(&since, None).unwrap_or(0);

    let mut seen: Vec<Seen> = tasks::tasks_of(db, &actor.eyes)
        .await?
        .into_iter()
        .filter(|task| task.space_id == space)
        .map(|task| {
            let due = task.due_date.as_ref().filter(|_| !task.done);
            Seen {
                overdue: due.is_some_and(|due| *due < today),
                due_soon: due.is_some_and(|due| *due >= today && *due <= soon),
                done_lately: task.done && task.done_at_ms.is_some_and(|at| at >= since_ms),
                task,
            }
        })
        .collect();
    seen.sort_by(|a, b| a.task.due_date.cmp(&b.task.due_date));

    let lists: Vec<_> = tasks::lists_of(db, &actor.eyes)
        .await?
        .into_iter()
        .filter(|list| list.space_id == space)
        .collect();
    let mut people = Vec::new();
    for person in tasks::members(db, space).await? {
        people.extend(tasks::member_wire(db, space, &person).await?);
    }
    // The guests of its boards have tasks there too (a guest sees their own board's people among its members).
    for list in &lists {
        for guest in tasks::guests(db, &list.id).await? {
            if !people.iter().any(|known| known["person_id"] == guest.as_str())
                && let Some(mut member) = tasks::member_wire(db, &format!("board:{}", list.id), &guest).await?
            {
                member["guest"] = json!(true);
                people.push(member);
            }
        }
    }
    let people: Vec<Value> = people
        .into_iter()
        .map(|member| {
            let id = member["person_id"].as_str().unwrap_or_default();
            let mut count = Count::default();
            seen.iter()
                .filter(|seen| seen.task.assignees.iter().any(|assigned| assigned == id))
                .for_each(|seen| count.add(seen));
            json!({
                "person_id": id, "name": member["name"], "role": member["role"], "me": id == actor.user_id,
                "guest": member["guest"] == true, "tasks": count.wire(),
            })
        })
        .collect();
    let lists: Vec<Value> = lists
        .iter()
        .map(|list| {
            let mut count = Count::default();
            seen.iter()
                .filter(|seen| seen.task.list_id == list.id)
                .for_each(|seen| count.add(seen));
            json!({"id": list.id, "name": list.name, "tasks": count.wire()})
        })
        .collect();

    let mut total = Count::default();
    seen.iter().for_each(|seen| total.add(seen));
    let nobody = |seen: &&Seen| !seen.task.done && seen.task.assignees.is_empty();
    let mut done: Vec<&Seen> = seen.iter().filter(|seen| seen.done_lately).collect();
    done.sort_by_key(|seen| std::cmp::Reverse(seen.task.done_at_ms));
    let mut totals = total.wire();
    totals["unassigned"] = json!(seen.iter().filter(nobody).count());
    Ok(json!({
        "space": {"id": space, "name": name, "role": role.name()},
        "today": today,
        "since": since,
        "tasks": totals,
        "people": people,
        "lists": lists,
        "overdue": shown(seen.iter().filter(|seen| seen.overdue)),
        "due_in_7_days": shown(seen.iter().filter(|seen| seen.due_soon)),
        "unassigned": shown(seen.iter().filter(nobody)),
        "done": shown(done.into_iter()),
        "comments": comments(db, actor, &seen, since_ms).await?,
    }))
}

/// The newest comments on these tasks since `since_ms`.
async fn comments(db: &mut Db, actor: &Actor, seen: &[Seen], since_ms: i64) -> Result<Vec<Value>> {
    let titles: std::collections::HashMap<&str, &str> = seen
        .iter()
        .map(|seen| (seen.task.id.as_str(), seen.task.title.as_str()))
        .collect();
    let space = match seen.first() {
        Some(seen) => seen.task.space_id.as_str(),
        None => return Ok(Vec::new()),
    };
    // A guest's space is their board; its tasks carry the space the list is in.
    let query = format!(
        "SELECT c.task_id, c.created_by, COALESCE(u.name, ''), c.text, c.created_ms FROM comments c \
         JOIN tasks t ON t.id = c.task_id AND t.deleted = 0 \
         JOIN {} a ON a.list_id = t.list_id AND a.user_id = ? AND a.space_id = ? \
         LEFT JOIN users u ON u.id = c.created_by \
         WHERE c.deleted = 0 AND c.created_ms >= ? ORDER BY c.created_ms DESC, c.rowid DESC LIMIT ?",
        crate::agents::lists_view(&actor.eyes)
    );
    let rows = db
        .query_map(&query, params![actor.eyes, space, since_ms, SHOWN as i64], |row| {
            let task: String = row.get(0)?;
            let text: String = row.get(3)?;
            let title = titles.get(task.as_str()).copied().unwrap_or_default();
            Ok(json!({
                "task_id": task, "task_title": title,
                "by": row.get::<_, String>(1)?, "by_name": row.get::<_, String>(2)?,
                "text": py::cut(&text, TEXT), "created_at": tasks::utc(row.get(4)?),
            }))
        })
        .await?;
    Ok(rows)
}

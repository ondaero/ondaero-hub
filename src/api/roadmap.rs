// SPDX-License-Identifier: GPL-3.0-or-later
//! One automatic feed and a separate, explicitly moderated suggestions inbox. Public responses never serialize a Task.
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{
    IntoResponse, Sse,
    sse::{Event, KeepAlive},
};
use axum::routing::get;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::watch;

use super::{
    Api, Door, Problem, actor, reply,
    rest::{Answer, Shared, body, fail},
};
use crate::{
    agents,
    db::OptionalExtension,
    http::Address,
    params, random,
    store::{digest, now_ms},
    tasks, work,
};

mod community;
mod titles;

const SPACE: &str = "Ondaero Development Dashboard";
const PLATFORMS: &[&str] = &["Web", "Windows", "Linux", "Android", "Hub"];
const AREAS: &[&str] = &["workspace", "devices", "island", "integrations", "cloud"];

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/api/v1/roadmap", get(page))
        .route("/api/v1/roadmap/events", get(events))
        .route("/api/v1/roadmap/ideas", axum::routing::post(community::submit))
        .route("/api/v1/roadmap/votes", axum::routing::post(community::vote))
        .route("/api/v1/lists/{id}/roadmap-votes", get(community::list_votes))
        .route("/api/v1/tasks/{id}/roadmap", get(manage).put(manage).delete(manage))
}

fn missing() -> Problem {
    Problem::new(StatusCode::NOT_FOUND, "not_found", "no such roadmap")
}

fn source(api: &Api) -> Result<&str, Problem> {
    api.hub
        .cloud()
        .map(|c| c.roadmap.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(missing)
}

fn text<'a>(args: &'a crate::py::Object, field: &str, limit: usize) -> Result<&'a str, Problem> {
    args.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.chars().count() <= limit
                && !s.contains(['@', '\0', '\r'])
                && !s.contains("://")
                && !["odt_", "oda_", "Bearer ", "PRIVATE KEY"].iter().any(|v| s.contains(v))
        })
        .ok_or_else(|| Problem::invalid(field, "use short public text without contacts, credentials or links"))
}

async fn manage(
    State(api): Shared,
    headers: HeaderMap,
    Path(id): Path<String>,
    method: Method,
    bytes: Bytes,
) -> Answer {
    let ideas = automatic(&api);
    let (space, board, name) = if ideas {
        let (space, list) = community::inbox(&api)?;
        (space, list, community::SPACE)
    } else {
        (source(&api)?, "", SPACE)
    };
    let who = actor(&api, &headers, Door::Rest).await?;
    agents::own_app(&who).map_err(fail(&api))?;
    let mut db = api.hub.db().await?;
    let mut tx = db.begin().await?;
    let sql = format!(
        "SELECT t.list_id FROM tasks t JOIN lists l ON l.id=t.list_id AND l.space_id=t.space_id
        JOIN spaces s ON s.id=t.space_id JOIN space_members m ON m.space_id=s.id
        WHERE t.id=? AND t.deleted=0 AND l.deleted=0 AND s.id=? AND s.name=? AND m.user_id=? AND m.role='owner'{}{}",
        if ideas {
            " AND EXISTS(SELECT 1 FROM roadmap_ideas i WHERE i.task_id=t.id)"
        } else {
            ""
        },
        tx.for_update()
    );
    let list: String = tx
        .query_row(&sql, [&id, space, name, &who.eyes], |r| r.get(0))
        .await
        .optional()?
        .ok_or_else(missing)?;
    if ideas && list != board {
        return Err(missing());
    }
    if method == Method::DELETE {
        tx.execute(
            "DELETE FROM roadmap_votes WHERE card_id IN (SELECT public_id FROM roadmap_cards WHERE task_id=?)",
            [&id],
        )
        .await?;
        tx.execute("DELETE FROM roadmap_cards WHERE task_id=?", [&id]).await?;
    } else if method == Method::PUT {
        let args = body(&bytes)?;
        super::ops::only(&args, &["title", "description", "platforms", "area"]).map_err(fail(&api))?;
        let title = text(&args, "title", 90)?;
        let description = text(&args, "description", 360)?;
        let area = text(&args, "area", 20)?;
        if !AREAS.contains(&area) {
            return Err(Problem::invalid("area", "unknown product area"));
        }
        let platforms = args
            .get("platforms")
            .and_then(Value::as_array)
            .filter(|a| {
                (ideas || !a.is_empty())
                    && a.len() <= PLATFORMS.len()
                    && a.iter()
                        .enumerate()
                        .all(|(i, v)| v.as_str().is_some_and(|p| PLATFORMS.contains(&p)) && !a[..i].contains(v))
            })
            .ok_or_else(|| Problem::invalid("platforms", "choose distinct platforms"))?;
        tx.execute("INSERT INTO roadmap_cards(task_id,list_id,space_id,public_id,headline,description,platforms,area,updated_ms)
            VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(task_id) DO UPDATE SET headline=excluded.headline,
            description=excluded.description,platforms=excluded.platforms,area=excluded.area,updated_ms=excluded.updated_ms",
            params![id,list,space,random::id(),title,description,json!(platforms).to_string(),area,now_ms()]).await?;
    }
    let card = tx
        .query_row(
            "SELECT headline,description,platforms,area FROM roadmap_cards
        WHERE task_id=? AND list_id=? AND space_id=?",
            [&id, &list, space],
            fields,
        )
        .await
        .optional()?;
    let development = if ideas && method == Method::PUT && tx.idea_boards.is_some() {
        let task = tasks::get_task(&mut tx, &who, &id).await.map_err(fail(&api))?;
        tasks::start_development(&mut tx, &who, &task)
            .await
            .map_err(fail(&api))?
    } else {
        None
    };
    tx.commit().await?;
    if let Some(task) = development {
        api.hub
            .task_changed(&mut db, &tasks::Changed::of(None, task, &who.user_id))
            .await;
    }
    let mut result = json!({"card":card});
    if ideas {
        result["idea"] = json!(true);
    }
    Ok(reply(StatusCode::OK, &result))
}

fn fields(r: &crate::db::Row) -> crate::db::Result<Value> {
    let platforms: Vec<String> = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
    Ok(
        json!({"title":r.get::<_,String>(0)?, "description":r.get::<_,String>(1)?,
        "platforms":platforms, "area":r.get::<_,String>(3)?}),
    )
}

fn status(done: bool, column: Option<String>, columns: String) -> &'static str {
    if done {
        return "released";
    }
    let cols = tasks::columns_of_text(Some(columns));
    let at = |key| column.is_some() && work::column_for(&cols, key) == column;
    if at("done") {
        "released"
    } else if at("review") || at("testing") {
        "testing"
    } else if at("in_progress") {
        "developing"
    } else {
        "planned"
    }
}

fn automatic(api: &Api) -> bool {
    api.hub.cloud().is_some_and(|c| c.roadmap_auto)
}

// Only literals can cross the public boundary. Never interpolate a title, list name or task code.
fn topic(list: &str, title: &str) -> (&'static str, &'static str, &'static str) {
    let has = |words: &[&str]| words.iter().any(|word| title.contains(word));
    match list {
        "Commercial Security & Compliance" | "Блокеры запуска" => {
            return ("workspace", "Product reliability", "Надёжность приложения");
        }
        "Billing & Payments"
        | "Pricing & Subscription System"
        | "Monetization & Strategy"
        | "Ondaero Business"
        | "Ondaero Enterprise"
        | "Ondaero Family" => return ("workspace", "Product improvements", "Развитие продукта"),
        _ => {}
    }
    if list.contains("Device") || has(&["устройств", "device", "bluetooth"]) {
        let (en, ru) = if has(&["bluetooth"]) {
            ("Bluetooth connectivity", "Подключение по Bluetooth")
        } else if has(&["клавиатур", "keyboard"]) {
            ("Keyboard support", "Поддержка клавиатур")
        } else if has(&["мыш", "mouse"]) {
            ("Mouse support", "Поддержка мышей")
        } else if has(&["контроллер", "геймпад", "gamepad"]) {
            ("Game controller support", "Поддержка игровых контроллеров")
        } else if has(&["аудио", "гарнитур", "наушник", "audio"]) {
            ("Audio device support", "Поддержка аудиоустройств")
        } else if has(&["батар", "заряд", "аккумулятор", "battery"]) {
            ("Battery monitoring", "Отображение заряда")
        } else if has(&["прошив", "обновлен", "firmware"]) {
            ("Device updates", "Обновления устройств")
        } else if has(&["каталог", "база данных", "catalog"]) {
            ("Device catalog", "Каталог устройств")
        } else if has(&["обнаруж", "поиск", "discovery"]) {
            ("Device discovery", "Поиск устройств")
        } else if has(&["интерфейс", "панель", "виджет"]) {
            ("Device controls", "Управление устройствами")
        } else {
            ("Device compatibility", "Совместимость устройств")
        };
        return ("devices", en, ru);
    }
    if has(&["roadmap", "дорожн"]) {
        return ("workspace", "Live roadmap", "Дорожная карта разработки");
    }
    if has(&["безопас", "защит", "security"]) {
        return ("workspace", "Product reliability", "Надёжность приложения");
    }
    if has(&["уведомлен", "notification"]) {
        return ("workspace", "Notifications", "Уведомления");
    }
    if has(&["календар", "calendar"]) {
        return ("workspace", "Calendar tools", "Работа с календарём");
    }
    if has(&["синхрон", "sync"]) {
        return ("cloud", "Data sync", "Синхронизация данных");
    }
    if has(&["авторизац", "вход", "регистрац", "sign-in"]) {
        return ("cloud", "Account access", "Вход в аккаунт");
    }
    if has(&["документац", "справк", "documentation"]) {
        return ("workspace", "Help and guides", "Справка и руководства");
    }
    if has(&["поиск", "search"]) {
        return ("workspace", "Search tools", "Поиск");
    }
    if has(&["интеграц", "integration", "webhook"]) {
        return ("integrations", "App integrations", "Интеграции приложений");
    }
    if has(&["сайт", "website"]) {
        return ("workspace", "Website improvements", "Обновление сайта");
    }
    match list {
        "Ondaero AI & Agents" if has(&["агент", "agent"]) => {
            ("integrations", "Agent tools", "Инструменты для агентов")
        }
        "Ondaero AI & Agents" => ("integrations", "Smart assistance", "Умные подсказки"),
        "Ondaero Automations" if has(&["триггер", "trigger"]) => {
            ("integrations", "Automation triggers", "Условия запуска автоматизаций")
        }
        "Ondaero Automations" => ("integrations", "Workflow automation", "Автоматизация задач"),
        "Ondaero Island Pro" => ("island", "Island controls", "Управление Island"),
        "Ondaero Cloud" => ("cloud", "Cloud services", "Облачные сервисы"),
        "Ondaero Workspace Pro" => ("workspace", "Workspace tools", "Инструменты рабочего пространства"),
        "Premium UI/UX & Onboarding" => ("workspace", "Getting started", "Знакомство с приложением"),
        _ => ("workspace", "Product improvements", "Развитие продукта"),
    }
}

type Rows = Vec<(Value, Option<i64>)>;

async fn roadmap_salt(api: &Api) -> Result<&String, Problem> {
    // Keep anonymous references stable across restarts and replicas without storing any task copy.
    api.roadmap
        .salt
        .get_or_try_init(|| async {
            let mut db = api.hub.db().await?;
            db.execute(
                "INSERT INTO kv(key,value) VALUES(?,?) ON CONFLICT(key) DO NOTHING",
                ["roadmap_salt", &json!(random::token_hex(32)).to_string()],
            )
            .await?;
            db.get("roadmap_salt")
                .await?
                .as_str()
                .filter(|s| s.len() == 64)
                .map(str::to_owned)
                .ok_or_else(missing)
        })
        .await
}

fn automatic_id(salt: &str, space: &str, task: &str) -> String {
    digest(&format!("{salt}:{space}:{task}"))[..16].to_owned()
}

async fn automatic_rows(api: &Api, space: &str) -> Result<Rows, Problem> {
    let salt = roadmap_salt(api).await?;
    let mut rows = api
        .hub
        .db()
        .await?
        .query_map(
            "SELECT t.id,t.title,l.name,t.updated_ms,t.done,t.column_id,l.columns,t.done_at_ms
         FROM tasks t JOIN lists l ON l.id=t.list_id AND l.space_id=t.space_id
         JOIN spaces s ON s.id=t.space_id
         WHERE s.id=? AND s.name=? AND t.deleted=0 AND l.deleted=0
         AND NOT EXISTS(SELECT 1 FROM roadmap_ideas i WHERE i.task_id=t.id)
         AND NOT EXISTS(SELECT 1 FROM roadmap_development d WHERE d.development_id=t.id)
         ORDER BY t.updated_ms / 86400000 DESC,t.id",
            [space, SPACE],
            |r| {
                let title = r.get::<_, String>(1)?.to_lowercase();
                let (area, en, ru) = topic(&r.get::<_, String>(2)?, &title);
                let platforms: Vec<_> = PLATFORMS
                    .iter()
                    .copied()
                    .filter(|_| !matches!(en, "Product improvements" | "Product reliability"))
                    .filter(|p| {
                        title
                            .split(|c: char| !c.is_alphanumeric())
                            .any(|w| w.eq_ignore_ascii_case(p))
                    })
                    .collect();
                let name = titles::choose(&title, (en, ru), &platforms);
                let id = automatic_id(salt, space, &r.get::<_, String>(0)?);
                let date = r.get::<_, i64>(3)?.max(0) / 86_400_000 * 86_400_000;
                let stage = status(r.get::<_, i64>(4)? != 0, r.get(5)?, r.get(6)?);
                Ok((
                    json!({"id": id, "status":stage,
                "area":area, "platforms":platforms, "updated_ms":date}),
                    r.get::<_, Option<i64>>(7)?,
                    name,
                ))
            },
        )
        .await?;
    titles::assign(&mut rows);
    Ok(rows.into_iter().map(|(card, done, _)| (card, done)).collect())
}

async fn approved_rows(api: &Api, space: &str) -> Result<Rows, Problem> {
    let rows = api
        .hub
        .db()
        .await?
        .query_map(
            "SELECT c.headline,c.description,c.platforms,c.area,c.public_id,c.updated_ms,
            t.done,t.column_id,l.columns,t.done_at_ms
         FROM roadmap_cards c JOIN tasks t ON t.id=c.task_id AND t.list_id=c.list_id AND t.space_id=c.space_id
         JOIN lists l ON l.id=c.list_id AND l.space_id=c.space_id JOIN spaces s ON s.id=c.space_id
         WHERE s.id=? AND s.name=? AND t.deleted=0 AND l.deleted=0 ORDER BY c.updated_ms DESC,c.public_id",
            [space, SPACE],
            |r| {
                let mut card = fields(r)?;
                card["id"] = json!(r.get::<_, String>(4)?);
                card["updated_ms"] = json!(r.get::<_, i64>(5)?);
                card["status"] = json!(status(r.get::<_, i64>(6)? != 0, r.get(7)?, r.get(8)?));
                Ok((card, r.get::<_, Option<i64>>(9)?))
            },
        )
        .await?;
    Ok(rows)
}

// Counts cover all stages, even when the caller selects just one.
async fn snapshot(
    api: &Api,
    platform: &str,
    area: &str,
    stage: &str,
    offset: usize,
    limit: usize,
) -> Result<Value, Problem> {
    let space = source(api)?;
    let rows = if automatic(api) {
        automatic_rows(api, space).await?
    } else {
        approved_rows(api, space).await?
    };
    let mut counts = json!({"planned":0,"developing":0,"testing":0,"released":0});
    let (mut week, mut month, mut total) = (0, 0, 0usize);
    let mut cards = Vec::new();
    let now = now_ms();
    for (card, completed) in rows {
        if (!area.is_empty() && card["area"] != area)
            || (!platform.is_empty()
                && !card["platforms"]
                    .as_array()
                    .is_some_and(|p| p.iter().any(|v| v == platform)))
        {
            continue;
        }
        let key = card["status"].as_str().unwrap_or("planned");
        counts[key] = json!(counts[key].as_u64().unwrap_or_default() + 1);
        if key == "released"
            && let Some(at) = completed.filter(|at| *at <= now)
        {
            week += i32::from(at >= now - 7 * 86_400_000);
            month += i32::from(at >= now - 30 * 86_400_000);
        }
        if !stage.is_empty() && key != stage {
            continue;
        }
        if total >= offset && cards.len() < limit {
            cards.push(card);
        }
        total += 1;
    }
    let next = (offset + cards.len() < total).then_some(offset + cards.len());
    Ok(json!({"cards":cards,"counts":counts,"total":total,"next":next,"completed_7d":week,"completed_30d":month}))
}

fn allowed(api: &Api, ip: &str) -> Result<(), Problem> {
    source(api)?;
    if !api.limits().roadmap.take(ip) {
        return Err(Problem::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "try again in a minute",
        ));
    }
    Ok(())
}

async fn page(State(api): Shared, Address(ip): Address, uri: Uri, headers: HeaderMap) -> Answer {
    allowed(&api, &ip)?;
    let q = crate::http::query(&uri);
    let arg = |k: &str| q.get(k).map_or("", String::as_str);
    let (platform, area, stage) = (arg("platform"), arg("area"), arg("stage"));
    if q.keys()
        .any(|k| !matches!(k.as_str(), "platform" | "area" | "stage" | "offset" | "limit"))
        || !matches!(stage, "" | "planned" | "developing" | "testing" | "released")
        || (!platform.is_empty() && !PLATFORMS.contains(&platform))
        || (!area.is_empty() && !AREAS.contains(&area))
    {
        return Err(Problem::invalid("filter", "unknown filter"));
    }
    let offset = arg("offset")
        .parse::<u32>()
        .ok()
        .or_else(|| arg("offset").is_empty().then_some(0))
        .ok_or_else(|| Problem::invalid("offset", "expected a nonnegative integer"))?;
    let limit = if arg("limit").is_empty() {
        40
    } else {
        arg("limit").parse().unwrap_or(0)
    };
    if !(1..=100).contains(&limit) {
        return Err(Problem::invalid("limit", "expected 1 to 100"));
    }
    let mut data = snapshot(&api, platform, area, stage, offset as usize, limit).await?;
    community::decorate(&api, &mut data, offset == 0, community::visitor(&headers)).await?;
    // Conditional requests only. Never put a revocable response in a shared or persistent cache.
    let tag = format!("\"{}\"", digest(&data.to_string()));
    let mut response = if headers.get(header::IF_NONE_MATCH).is_some_and(|v| v == tag.as_str()) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        reply(StatusCode::OK, &data)
    };
    response
        .headers_mut()
        .insert(header::ETAG, tag.parse().expect("quoted hex"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

// One worker per Hub, regardless of how many anonymous tabs are open. Watch only the public projection.
#[derive(Default)]
pub(super) struct Feed {
    sender: OnceLock<watch::Sender<String>>,
    salt: tokio::sync::OnceCell<String>,
}

async fn events(State(api): Shared, Address(ip): Address) -> Answer {
    allowed(&api, &ip)?;
    let sender = api.roadmap.sender.get_or_init(|| {
        let (tx, _) = watch::channel(String::new());
        let updates = tx.clone();
        let weak = Arc::downgrade(&api);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(api) = weak.upgrade() else { break };
                if api.hub.stopping() {
                    break;
                }
                if updates.receiver_count() == 0 {
                    continue;
                }
                let mark = community::public_snapshot(&api)
                    .await
                    .map(|v| digest(&v.to_string()))
                    .unwrap_or_default();
                updates.send_if_modified(|old| {
                    if *old == mark {
                        return false;
                    }
                    *old = mark;
                    true
                });
            }
        });
        tx
    });
    if sender.receiver_count() >= 1000 {
        return Err(Problem::new(StatusCode::TOO_MANY_REQUESTS, "busy", "retry later"));
    }
    let stream = futures_util::stream::unfold((sender.subscribe(), true), |(mut rx, first)| async move {
        if !first {
            rx.changed().await.ok()?;
        }
        Some((
            Ok::<_, std::convert::Infallible>(Event::default().data("refresh")),
            (rx, false),
        ))
    });
    let mut response = Sse::new(stream).keep_alive(KeepAlive::default()).into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", "no".parse().unwrap());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Ok(response)
}

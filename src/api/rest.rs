// SPDX-License-Identifier: GPL-3.0-or-later
//! REST `/api/v1` (docs/api.md, `GET /api/v1/openapi.json`).

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde_json::{Value, json};

use super::{Api, Door, Problem, actor, approval, calendar, ops, reply};
use crate::py::Object;
use crate::tasks;

pub(super) type Answer = Result<Response, Problem>;
pub(super) type Shared = State<Arc<Api>>;

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/api/v1", get(index))
        .route("/api/v1/openapi.json", get(openapi))
        .route("/api/v1/me", get(me).patch(update_me))
        .route("/api/v1/lists", get(lists).post(create_list))
        .route(
            "/api/v1/lists/{id}",
            axum::routing::patch(update_list).delete(delete_list),
        )
        .route("/api/v1/people", get(people))
        .route("/api/v1/tags", get(list_tags))
        .route("/api/v1/calendars", get(calendars))
        .route("/api/v1/calendars/events", get(calendar_events))
        .route("/api/v1/calendars/events/{id}", get(calendar_event))
        .route("/api/v1/calendars/accounts", post(calendar_connect))
        .route(
            "/api/v1/calendars/accounts/{id}",
            axum::routing::delete(calendar_disconnect),
        )
        .route("/api/v1/calendars/google/finish", post(calendar_google))
        .route("/api/v1/calendars/sync", post(calendar_sync))
        .route("/api/v1/calendars/{id}", axum::routing::patch(calendar_choose))
        .route("/api/v1/approvals", get(approvals))
        .route("/api/v1/approvals/{id}/approve", post(approve))
        .route("/api/v1/approvals/{id}/reject", post(reject))
        .route("/api/v1/spaces", get(spaces).post(create_space))
        .route(
            "/api/v1/spaces/{space}/members/{person}",
            put(set_member).delete(remove_member),
        )
        .route("/api/v1/spaces/{space}/overview", get(team_overview))
        .route("/api/v1/personal-plan", get(list_personal_plan))
        .route("/api/v1/lists/{id}/layout", put(set_layout))
        .route("/api/v1/personal-plan/{id}", put(set_personal_plan))
        .route("/api/v1/order", get(personal_order))
        .route("/api/v1/order/views/{id}", put(set_sort))
        .route("/api/v1/order/my-day/{id}", put(set_day_rank))
        .route("/api/v1/tasks/{id}/move", post(move_task))
        .route("/api/v1/board-invites", post(board_invite))
        .route("/api/v1/invites", get(invite_list).post(invite_create))
        .route("/api/v1/invites/{id}/accept", post(invite_accept))
        .route("/api/v1/invites/{id}", axum::routing::delete(invite_revoke))
        .route("/api/v1/tasks", get(list_tasks).post(create_task))
        .route(
            "/api/v1/tasks/{id}",
            get(get_task).patch(update_task).delete(delete_task),
        )
        .route("/api/v1/tasks/{id}/comments", get(list_comments).post(add_comment))
        .route("/api/v1/tasks/{id}/complete", post(complete))
        .route("/api/v1/tasks/{id}/reopen", post(reopen))
        .route("/api/v1/tasks/{id}/my-day", put(set_my_day).delete(clear_my_day))
        .route("/api/v1/tasks/{id}/reminder", put(set_reminder).delete(clear_reminder))
        .route("/api/v1/tokens", get(tokens).post(create_token))
        .route("/api/v1/tokens/{id}", axum::routing::delete(revoke_token))
}

/// What only a cloud hub serves.
pub fn cloud_routes() -> Router<Arc<Api>> {
    Router::new().route("/api/v1/me/export", get(export))
}

/// Everything the caller can read, with a device's token only (an API token is for scripts, not for taking it all).
async fn export(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::export(&api, &actor).await.map_err(fail(&api))?,
    ))
}

const OPENAPI: &str = include_str!("openapi.json");

async fn index(State(api): Shared) -> Response {
    reply(
        StatusCode::OK,
        &json!({"name": "Ondaero Hub API", "version": crate::VERSION, "openapi": format!("{}/api/v1/openapi.json", api.public_url),
                "mcp": api.mcp_url}),
    )
}

async fn openapi(State(api): Shared) -> Response {
    let mut document: Value = serde_json::from_str(OPENAPI).unwrap_or_default();
    document["servers"] = json!([{"url": format!("{}/api/v1", api.public_url)}]);
    reply(StatusCode::OK, &document)
}

/// The body as a JSON object (an empty body is an empty object).
pub(super) fn body(bytes: &[u8]) -> Result<Object, Problem> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Object::new());
    }
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(Problem::new(
            StatusCode::BAD_REQUEST,
            "bad_json",
            "the body must be a JSON object",
        )),
    }
}

pub(super) fn fail(api: &Api) -> impl Fn(crate::tasks::Error) -> Problem + '_ {
    move |error| Problem::of(api, error)
}

/// The task's version as a strong entity tag.
fn etag(version: i64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{version}\"")).unwrap_or(HeaderValue::from_static("\"0\""))
}

fn with_etag(mut response: Response, value: &Value) -> Response {
    if let Some(version) = value["version"].as_i64() {
        response.headers_mut().insert(header::ETAG, etag(version));
    }
    response
}

async fn me(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(StatusCode::OK, &ops::me(&api, &actor).await.map_err(fail(&api))?))
}

async fn update_me(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    Ok(reply(
        StatusCode::OK,
        &ops::update_me(&api, &actor, &args).await.map_err(fail(&api))?,
    ))
}

async fn lists(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::lists(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn people(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::people(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn spaces(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::spaces(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn list_tags(State(api): Shared, headers: HeaderMap, uri: Uri) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let found = ops::list_tags(&api, &actor, &query_args(&uri)).await;
    Ok(reply(StatusCode::OK, &found.map_err(fail(&api))?))
}

async fn calendars(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let found = calendar::list(&api, &actor).await;
    Ok(reply(StatusCode::OK, &found.map_err(fail(&api))?))
}

async fn calendar_events(State(api): Shared, headers: HeaderMap, uri: Uri) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let found = calendar::range(&api, &actor, &query_args(&uri)).await;
    Ok(reply(StatusCode::OK, &found.map_err(fail(&api))?))
}

async fn calendar_event(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = Object::from_iter([("event_id".to_string(), json!(id))]);
    let found = calendar::one(&api, &actor, &args).await;
    Ok(reply(StatusCode::OK, &found.map_err(fail(&api))?))
}

async fn calendar_connect(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = calendar::connect(&api, &actor, &body(&bytes)?).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

async fn calendar_google(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = calendar::finish_google(&api, &actor, &body(&bytes)?).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

async fn calendar_disconnect(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = calendar::disconnect(&api, &actor, &id).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

async fn calendar_sync(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = calendar::sync(&api, &actor).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

async fn calendar_choose(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = calendar::choose(&api, &actor, &id, &body(&bytes)?).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

async fn approvals(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let found = approval::list(&api, &actor).await;
    Ok(reply(StatusCode::OK, &found.map_err(fail(&api))?))
}

async fn approve(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = approval::decide(&api, &actor, &id, true).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

async fn reject(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let done = approval::decide(&api, &actor, &id, false).await;
    Ok(reply(StatusCode::OK, &done.map_err(fail(&api))?))
}

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Problem> {
    let key = headers
        .get("idempotency-key")
        .map(|value| value.to_str().map(str::to_string))
        .transpose()
        .map_err(|_| Problem::invalid("Idempotency-Key", "printable ASCII"))?;
    Ok(key)
}

async fn create_space(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    let key = idempotency_key(&headers)?;
    let (value, replayed) = ops::create_space_once(&api, &actor, &args, key.as_deref())
        .await
        .map_err(fail(&api))?;
    let mut response = reply(if replayed { StatusCode::OK } else { StatusCode::CREATED }, &value);
    if replayed {
        response
            .headers_mut()
            .insert("idempotent-replayed", HeaderValue::from_static("true"));
    }
    Ok(response)
}

async fn team_overview(State(api): Shared, Path(space): Path<String>, headers: HeaderMap, uri: Uri) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = query_args(&uri);
    Ok(reply(
        StatusCode::OK,
        &ops::team_overview(&api, &actor, &space, &args)
            .await
            .map_err(fail(&api))?,
    ))
}

/// The address's query as a JSON object of strings.
fn query_args(uri: &Uri) -> Object {
    crate::http::query(uri)
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect()
}

async fn set_member(
    State(api): Shared,
    headers: HeaderMap,
    Path((space, person)): Path<(String, String)>,
    bytes: Bytes,
) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    let value = ops::set_member(&api, &actor, &space, &person, &args)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &value))
}

async fn remove_member(
    State(api): Shared,
    headers: HeaderMap,
    Path((space, person)): Path<(String, String)>,
) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    ops::remove_member(&api, &actor, &space, &person)
        .await
        .map_err(fail(&api))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn create_list(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    Ok(reply(
        StatusCode::CREATED,
        &ops::create_list(&api, &actor, &args).await.map_err(fail(&api))?,
    ))
}

async fn update_list(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    Ok(reply(
        StatusCode::OK,
        &ops::update_list(&api, &actor, &id, &args).await.map_err(fail(&api))?,
    ))
}

async fn delete_list(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    ops::delete_list(&api, &actor, &id).await.map_err(fail(&api))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn list_tasks(State(api): Shared, headers: HeaderMap, uri: Uri) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = query_args(&uri);
    Ok(reply(
        StatusCode::OK,
        &ops::list_tasks(&api, &actor, &args).await.map_err(fail(&api))?,
    ))
}

async fn create_task(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    if args.contains_key("request_id") {
        return Err(Problem::invalid(
            "request_id",
            "over REST the key goes in the Idempotency-Key header",
        ));
    }
    let key = idempotency_key(&headers)?;
    let (value, replayed) = ops::create_task(&api, &actor, &args, key.as_deref())
        .await
        .map_err(fail(&api))?;
    let status = if replayed { StatusCode::OK } else { StatusCode::CREATED };
    let mut response = reply(status, &value);
    if replayed {
        response
            .headers_mut()
            .insert("idempotent-replayed", HeaderValue::from_static("true"));
    }
    if let Some(id) = value["task_id"].as_str()
        && let Ok(location) = HeaderValue::from_str(&format!("/api/v1/tasks/{id}"))
    {
        response.headers_mut().insert(header::LOCATION, location);
    }
    Ok(with_etag(response, &value))
}

async fn list_personal_plan(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::list_personal_plan(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn set_layout(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::set_layout(&api, &actor, &id, &body(&bytes)?)
            .await
            .map_err(fail(&api))?,
    ))
}

async fn personal_order(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::personal_order(&api, &actor).await.map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &value))
}

async fn set_sort(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::set_sort(&api, &actor, &id, &body(&bytes)?)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &value))
}

async fn set_day_rank(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::set_day_rank(&api, &actor, &id, &body(&bytes)?)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &value))
}

async fn move_task(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::move_task(&api, &actor, &id, &body(&bytes)?)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &value))
}

async fn set_personal_plan(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::set_personal_plan(&api, &actor, &id, &body(&bytes)?)
            .await
            .map_err(fail(&api))?,
    ))
}
async fn invite_list(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::invite_list(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn board_invite(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::board_invite(&api, &actor, &body(&bytes)?)
            .await
            .map_err(fail(&api))?,
    ))
}

async fn invite_create(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::CREATED,
        &ops::invite_create(&api, &actor, &body(&bytes)?)
            .await
            .map_err(fail(&api))?,
    ))
}

async fn invite_accept(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::invite_accept(&api, &actor, &id).await.map_err(fail(&api))?,
    ))
}

async fn invite_revoke(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    ops::invite_revoke(&api, &actor, &id).await.map_err(fail(&api))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
async fn list_comments(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::list_comments(&api, &actor, &id).await.map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &value))
}

async fn add_comment(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    let value = ops::add_comment(&api, &actor, &id, &args).await.map_err(fail(&api))?;
    Ok(reply(StatusCode::CREATED, &value))
}
async fn get_task(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let (task, version) = ops::get_task(&api, &actor, &id).await.map_err(fail(&api))?;
    let mut response = reply(StatusCode::OK, &task);
    response.headers_mut().insert(header::ETAG, etag(version));
    Ok(response)
}

/// The version an edit was made on: `If-Match: "7"`, or `"version": 7` in the body. One of them is needed.
fn expected_version(headers: &HeaderMap, args: &mut Object) -> Result<i64, Problem> {
    let from_body = args.remove("version");
    if let Some(value) = headers.get(header::IF_MATCH) {
        let text = value.to_str().unwrap_or_default().trim();
        let text = text.strip_prefix("W/").unwrap_or(text).trim_matches('"');
        return text
            .parse()
            .map_err(|_| Problem::invalid("If-Match", "the task's version, as its ETag gives it"));
    }
    match from_body {
        Some(Value::Number(number)) if number.as_i64().is_some() => Ok(number.as_i64().unwrap_or_default()),
        Some(_) => Err(Problem::invalid("version", "a whole number")),
        None => Err(Problem::new(
            StatusCode::PRECONDITION_REQUIRED,
            "version_required",
            "say which version you edited: If-Match with the task's ETag, or \"version\" in the body",
        )),
    }
}

async fn update_task(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let mut args = body(&bytes)?;
    let version = expected_version(&headers, &mut args)?;
    let patch = ops::patch_of(&args, &[]).map_err(fail(&api))?;
    let value = ops::update_task(&api, &actor, &id, &patch, Some(version))
        .await
        .map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn delete_task(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    ops::delete_task(&api, &actor, &id).await.map_err(fail(&api))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn complete(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::set_done(&api, &actor, &id, true).await.map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn reopen(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::set_done(&api, &actor, &id, false).await.map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn set_my_day(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    ops::only(&args, &["date"]).map_err(fail(&api))?;
    let date = ops::text(&args, "date")
        .map_err(fail(&api))?
        .unwrap_or_else(|| "today".into());
    let value = ops::set_my_day(&api, &actor, &id, Some(&date))
        .await
        .map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn clear_my_day(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::set_my_day(&api, &actor, &id, None).await.map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn set_reminder(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    ops::only(&args, &["at", "repeat"]).map_err(fail(&api))?;
    let at = ops::required(&args, "at").map_err(fail(&api))?;
    let repeat = tasks::Change::of(&args, "repeat").map_err(fail(&api))?;
    let value = ops::set_reminder(&api, &actor, &id, Some(&at), &repeat)
        .await
        .map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn clear_reminder(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let value = ops::set_reminder(&api, &actor, &id, None, &tasks::Change::Keep)
        .await
        .map_err(fail(&api))?;
    Ok(with_etag(reply(StatusCode::OK, &value), &value))
}

async fn tokens(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::tokens(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn create_token(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    Ok(reply(
        StatusCode::CREATED,
        &ops::create_token(&api, &actor, &args).await.map_err(fail(&api))?,
    ))
}

async fn revoke_token(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    ops::revoke_token(&api, &actor, &id).await.map_err(fail(&api))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

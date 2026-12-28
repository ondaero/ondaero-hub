// SPDX-License-Identifier: GPL-3.0-or-later
//! What the Ondaero apps manage integrations with (`agents`), only with a device's own token; the consent to an MCP
//! client the website shows; and the work on tasks and the dashboard over REST.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, patch, post};
use serde_json::{Value, json};

use super::rest::{Answer, Shared, body, fail};
use super::{Api, Door, Problem, actor, oauth, ops, reply};
use crate::agents;
use crate::tasks::{self, Actor};

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/api/v1/integrations", get(list))
        .route("/api/v1/integrations/{id}", patch(update).delete(disconnect))
        .route("/api/v1/integrations/{id}/log", get(log))
        .route("/api/v1/spaces/{space}/integrations", get(space).put(set_space))
        .route("/api/v1/spaces/{space}/statistics", get(statistics))
        .route("/api/v1/agents", get(agents_here))
        .route("/api/v1/notifications", post(notify))
        .route("/api/v1/notifications/people", get(may_tell))
        .route("/api/v1/notifications/sources", get(sources))
        .route("/api/v1/notifications/sources/{id}", patch(mute))
        .route("/api/v1/tasks/{id}/work", patch(set_details))
        .route("/api/v1/tasks/{id}/status", post(set_status))
        .route("/api/v1/tasks/{id}/claim", post(claim).delete(release))
        .route("/api/v1/tasks/{id}/links", post(add_link))
        .route("/api/v1/tasks/{id}/reports", post(add_report))
        .route("/api/v1/tasks/{id}/history", get(history))
}

/// The website's consent page.
pub fn cloud_routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/api/v1/oauth/request", post(request))
        .route("/api/v1/oauth/decision", post(decide))
}

/// The person at their own app: nothing else manages what integrations may do.
async fn person(api: &Api, headers: &HeaderMap) -> Result<Actor, Problem> {
    let actor = actor(api, headers, Door::Rest).await?;
    agents::own_app(&actor).map_err(fail(api))?;
    Ok(actor)
}

async fn listed(api: &Api, actor: &Actor) -> Answer {
    let mut db = api.hub.db().await?;
    let found = agents::integrations(&mut db, &actor.user_id).await.map_err(fail(api))?;
    // What each space lets integrations do: the owner's word and the person's own.
    let spaces: Vec<Value> = agents::policies(&mut db, &actor.user_id)
        .await
        .map_err(fail(api))?
        .into_iter()
        .map(|(space, (policy, mine))| json!({"space_id": space, "policy": policy, "mine": mine}))
        .collect();
    Ok(reply(
        StatusCode::OK,
        &json!({"integrations": found, "spaces": spaces, "mcp_url": api.mcp_url, "notifications": true,
            "notify_people": true}),
    ))
}

async fn list(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = person(&api, &headers).await?;
    listed(&api, &actor).await
}

async fn update(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = person(&api, &headers).await?;
    let args = body(&bytes)?;
    ops::only(
        &args,
        &[
            "name",
            "access",
            "spaces",
            "all_spaces",
            "create_spaces",
            "calendar",
            "approval",
            "notify",
            "notify_people",
        ],
    )
    .map_err(fail(&api))?;
    agents::update(&mut api.hub.db().await?, &actor, &id, &args)
        .await
        .map_err(fail(&api))?;
    listed(&api, &actor).await
}

async fn disconnect(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = person(&api, &headers).await?;
    agents::revoke(&mut api.hub.db().await?, &actor.user_id, &id)
        .await
        .map_err(fail(&api))?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn log(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = person(&api, &headers).await?;
    let log = agents::log(&mut api.hub.db().await?, &actor, &id)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &log))
}

async fn space(State(api): Shared, headers: HeaderMap, Path(space): Path<String>) -> Answer {
    let actor = person(&api, &headers).await?;
    let access = agents::space_access(&mut api.hub.db().await?, &actor, &space)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &access))
}

async fn set_space(State(api): Shared, headers: HeaderMap, Path(space): Path<String>, bytes: Bytes) -> Answer {
    let actor = person(&api, &headers).await?;
    let args = body(&bytes)?;
    ops::only(&args, &["policy", "mine"]).map_err(fail(&api))?;
    let mut db = api.hub.db().await?;
    agents::set_space_access(&mut db, &actor, &space, &args)
        .await
        .map_err(fail(&api))?;
    let access = agents::space_access(&mut db, &actor, &space)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &access))
}

// Consent to an MCP client

/// The request the website passes on: `{"request": {…}}`, the authorization request's own parameters.
fn passed_on(value: Option<&Value>) -> oauth::Params {
    oauth::REQUEST
        .iter()
        .filter_map(|key| Some((key.to_string(), value?.get(key)?.as_str()?.to_string())))
        .collect()
}

/// A request that is not to be asked about: where to send the person, if anywhere.
fn unfit(redirect: Option<String>) -> Problem {
    let mut problem = Problem::new(
        StatusCode::BAD_REQUEST,
        "bad_authorization_request",
        "this app's request is not valid: start again from the app",
    );
    problem.body["error"]["redirect"] = json!(redirect);
    problem
}

/// Who asks and for what, with the spaces and boards the person may open to them.
async fn request(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = person(&api, &headers).await?;
    let args = body(&bytes)?;
    let asked = oauth::request(&api, &passed_on(args.get("request")))
        .await
        .map_err(unfit)?;
    Ok(reply(
        StatusCode::OK,
        &json!({
            "client": {"id": asked.client_id(), "name": asked.client_name(), "returns_to": asked.comes_back_to()},
            "write": asked.write,
            "person": ops::me(&api, &actor).await.map_err(fail(&api))?["user"],
        }),
    ))
}

/// The person's answer. The website carries their own token in a header, so no other page can answer for them.
async fn decide(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = person(&api, &headers).await?;
    let args = body(&bytes)?;
    ops::only(
        &args,
        &[
            "request",
            "allow",
            "write",
            "spaces",
            "all_spaces",
            "create_spaces",
            "calendar",
            "approval",
        ],
    )
    .map_err(fail(&api))?;
    let asked = oauth::request(&api, &passed_on(args.get("request")))
        .await
        .map_err(unfit)?;
    if ops::boolean(&args, "allow").map_err(fail(&api))? != Some(true) {
        return Ok(reply(StatusCode::OK, &json!({"redirect": asked.refused(&api)})));
    }
    let write = ops::boolean(&args, "write").map_err(fail(&api))? == Some(true);
    if write && !asked.write {
        return Err(Problem::invalid("write", "the app asked only to read"));
    }
    let mut db = api.hub.db().await?;
    let grants = agents::grants_of(&mut db, &actor.user_id, &args)
        .await
        .map_err(fail(&api))?;
    let scopes = if write {
        format!("{} {}", tasks::READ, tasks::WRITE)
    } else {
        tasks::READ.to_string()
    };
    let redirect = asked.allowed(&api, &mut db, &actor.user_id, &scopes, &grants).await?;
    Ok(reply(StatusCode::OK, &json!({"redirect": redirect})))
}

// The work on tasks

async fn statistics(State(api): Shared, headers: HeaderMap, Path(space): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let found = ops::statistics(&api, &actor, &space).await.map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &found))
}

/// Whom the caller may send notifications to.
async fn may_tell(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let found = agents::may_tell(&mut api.hub.db().await?, &actor)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &found))
}

/// The other people's integrations that send this person notifications.
async fn sources(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = person(&api, &headers).await?;
    let found = agents::sources(&mut api.hub.db().await?, &actor)
        .await
        .map_err(fail(&api))?;
    Ok(reply(StatusCode::OK, &found))
}

async fn mute(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
    let actor = person(&api, &headers).await?;
    let args = body(&bytes)?;
    ops::only(&args, &["muted"]).map_err(fail(&api))?;
    let muted = ops::boolean(&args, "muted")
        .map_err(fail(&api))?
        .ok_or_else(|| Problem::invalid("muted", "true or false"))?;
    let mut db = api.hub.db().await?;
    agents::mute(&mut db, &actor, &id, muted).await.map_err(fail(&api))?;
    Ok(reply(
        StatusCode::OK,
        &agents::sources(&mut db, &actor).await.map_err(fail(&api))?,
    ))
}

/// A notification to the caller's own person and the people they chose for the integration.
async fn notify(State(api): Shared, headers: HeaderMap, bytes: Bytes) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    let args = body(&bytes)?;
    if !api.may_notify(&actor) {
        return Err(Problem::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "too many notifications: wait a minute",
        ));
    }
    Ok(reply(
        StatusCode::OK,
        &ops::notify(&api, &actor, &args).await.map_err(fail(&api))?,
    ))
}

async fn agents_here(State(api): Shared, headers: HeaderMap) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::list_agents(&api, &actor).await.map_err(fail(&api))?,
    ))
}

async fn history(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::task_history(&api, &actor, &id).await.map_err(fail(&api))?,
    ))
}

async fn release(State(api): Shared, headers: HeaderMap, Path(id): Path<String>) -> Answer {
    let actor = actor(&api, &headers, Door::Rest).await?;
    Ok(reply(
        StatusCode::OK,
        &ops::release_task(&api, &actor, &id).await.map_err(fail(&api))?,
    ))
}

/// A change of one task whose fields are the body.
macro_rules! change {
    ($name:ident, $does:path) => {
        async fn $name(State(api): Shared, headers: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> Answer {
            let actor = actor(&api, &headers, Door::Rest).await?;
            let args = body(&bytes)?;
            Ok(reply(
                StatusCode::OK,
                &$does(&api, &actor, &id, &args).await.map_err(fail(&api))?,
            ))
        }
    };
}

change!(set_details, ops::set_details);
change!(set_status, ops::set_status);
change!(claim, ops::claim_task);
change!(add_link, ops::add_link);
change!(add_report, ops::add_report);

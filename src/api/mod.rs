// SPDX-License-Identifier: GPL-3.0-or-later
//! The API listener: REST `/api/v1`, MCP `/mcp`, and the OAuth 2.1 server MCP clients sign in with.
//!
//! It is a listener of its own (`ONDAERO_HUB_API_PORT`, 47803), plain HTTP on 127.0.0.1 by default: only this
//! computer reaches it, until a reverse proxy with a real certificate puts it on the internet (`PUBLIC_URL`).
//! REST and MCP both call `ops`, which calls `tasks` and tells the devices through `hub`:
//! one database, one set of rules, one sync.
//!
//! Nothing here logs a token or what a task says.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::calendar::Trouble;
use crate::hub::Hub;
use crate::joining::Window;
use crate::tasks::{self, Actor};

mod approval;
mod calendar;
mod fetch;
mod integrations;
mod mcp;
pub mod oauth;
pub mod ops;
mod planning;
mod rest;
mod roadmap;
mod team;

pub(crate) use approval::forget_old as forget_old_approvals;
pub(crate) use fetch::{connector as tls_connector, public as is_public};

/// A request body is at most this big.
pub const BODY_MAX: usize = 256 * 1024;

pub struct Api {
    pub hub: Arc<Hub>,
    /// Where clients reach the API (no `/` at the end): the OAuth issuer.
    pub public_url: String,
    /// The MCP server's own address: the audience of its OAuth tokens.
    pub mcp_url: String,
    pub origins: Vec<String>,
    pub oauth: Mutex<oauth::Memory>,
    /// How often each integration asks, and deletes.
    limits: Mutex<Limits>,
    roadmap: roadmap::Feed,
}

/// An integration's requests a minute, and the tasks it may delete in an hour: one gone wrong neither floods the hub
/// nor empties a board.
const CALLS_A_MINUTE: usize = 240;
const DELETES_AN_HOUR: usize = 30;
/// Notifications one caller sends in a minute.
const NOTIFICATIONS_A_MINUTE: usize = 30;

struct Limits {
    calls: Window,
    roadmap: Window,
    proposals: Window,
    votes: Window,
    deletes: Window,
    notifications: Window,
}

impl Api {
    pub fn new(hub: Arc<Hub>, public_url: &str, origins: Vec<String>) -> Arc<Api> {
        Api::at(hub, public_url, None, origins)
    }

    /// With the MCP server at an address of its own.
    pub fn at(hub: Arc<Hub>, public_url: &str, mcp_url: Option<String>, origins: Vec<String>) -> Arc<Api> {
        let public_url = public_url.trim_end_matches('/').to_string();
        Arc::new(Api {
            hub,
            mcp_url: mcp_url.unwrap_or_else(|| format!("{public_url}/mcp")),
            public_url,
            origins,
            oauth: Mutex::new(oauth::Memory::default()),
            roadmap: roadmap::Feed::default(),
            limits: Mutex::new(Limits {
                roadmap: Window::new(120, 60),
                proposals: Window::new(5, 3600),
                votes: Window::new(45, 60),
                calls: Window::new(CALLS_A_MINUTE, 60),
                deletes: Window::new(DELETES_AN_HOUR, 3600),
                notifications: Window::new(NOTIFICATIONS_A_MINUTE, 60),
            }),
        })
    }

    /// Where a client learns who gives tokens for the MCP server (RFC 9728: the well-known part goes before its path).
    pub fn resource_metadata(&self) -> String {
        let host = self.mcp_url.strip_suffix("/mcp").unwrap_or(&self.public_url);
        format!("{host}/.well-known/oauth-protected-resource/mcp")
    }

    fn limits(&self) -> std::sync::MutexGuard<'_, Limits> {
        self.limits.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Counts one more task deleted by an integration.
    pub fn may_delete(&self, actor: &Actor) -> bool {
        crate::agents::id_of(actor).is_none_or(|id| self.limits().deletes.take(id))
    }

    /// Counts one more notification of this caller.
    fn may_notify(&self, actor: &Actor) -> bool {
        self.limits().notifications.take(&actor.eyes)
    }

    fn memory(&self) -> std::sync::MutexGuard<'_, oauth::Memory> {
        self.oauth.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub fn router(api: Arc<Api>) -> Router {
    Router::new()
        .merge(
            Router::new()
                .route("/healthz", axum::routing::get(crate::http::healthz))
                .with_state(api.hub.clone()),
        )
        .merge(rest::routes())
        .merge(integrations::routes())
        .merge(mcp::routes())
        .merge(oauth::routes())
        .merge(oauth::own_page())
        .fallback(|| async { not_found() })
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .layer(axum::middleware::from_fn(crate::http::watched))
        .with_state(api)
}

/// The API's routes for a cloud hub, without a fallback (they are merged with the device side's): REST, MCP and
/// the OAuth server, whose consent page is the website's (a person is signed in there).
pub fn cloud_routes(api: Arc<Api>) -> Router {
    Router::new()
        .merge(rest::routes())
        .merge(rest::cloud_routes())
        .merge(roadmap::routes())
        .merge(integrations::routes())
        .merge(integrations::cloud_routes())
        .merge(mcp::routes())
        .merge(oauth::routes())
        .merge(oauth::app_page())
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(api)
}

/// The API's answer to an address it does not have.
pub fn not_found() -> Response {
    Problem::new(StatusCode::NOT_FOUND, "not_found", "no such address").into_response()
}

/// Where a token may be used.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Door {
    Rest,
    Mcp,
}

/// Who the request's bearer token is: an API token, an MCP client's OAuth token (MCP only, and only one issued
/// for this server), or a device's own token (REST only).
pub async fn actor(api: &Api, headers: &HeaderMap, door: Door) -> Result<Actor, Problem> {
    let token = crate::http::bearer(headers);
    if token.is_empty() {
        return Err(Problem::unauthorized(api, door, "a bearer token is needed"));
    }
    let mut db = api.hub.db().await?;
    let db = &mut db;
    let found = if token.starts_with("odt_") {
        match tasks::token_user(db, &token)
            .await
            .map_err(|error| Problem::of(api, error))?
        {
            Some((id, _, write)) => crate::agents::caller(db, &id, write, format!("token:{id}"))
                .await
                .map_err(|error| Problem::of(api, error))?,
            None => None,
        }
    } else if token.starts_with("oda_") && door == Door::Mcp {
        oauth::access(db, &token, &api.mcp_url)
            .await
            .map_err(|error| Problem::of(api, error))?
    } else {
        None
    };
    if let Some(mut found) = found {
        if found.approval && door == Door::Rest {
            // What needs the person's approval is asked over MCP, which keeps it for them; REST has no way around.
            found.write = false;
        }
        if !api.hub.lock().disabled.contains(&found.user_id) {
            if !api.limits().calls.take(&found.eyes) {
                return Err(Problem::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too_many_requests",
                    "too many requests: wait a minute",
                ));
            }
            return Ok(found);
        }
    } else if door == Door::Rest
        && let Some(device) = api.hub.device_of(db, &token).await?
    {
        return Ok(Actor::person(&device.user_id, true, format!("device:{}", device.id)));
    }
    Err(Problem::unauthorized(
        api,
        door,
        "the token is unknown, revoked or expired",
    ))
}

/// An error answer: `{"error": {"code", "message", …}}` with its status.
#[derive(Debug)]
pub struct Problem {
    pub status: StatusCode,
    pub body: Value,
    pub challenge: Option<String>,
}

impl Problem {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Problem {
        Problem {
            status,
            body: json!({"error": {"code": code, "message": message.into()}}),
            challenge: None,
        }
    }

    pub fn invalid(field: &str, message: impl Into<String>) -> Problem {
        let mut problem = Problem::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid", message);
        problem.body["error"]["field"] = json!(field);
        problem
    }

    pub fn unauthorized(api: &Api, door: Door, message: &str) -> Problem {
        let mut problem = Problem::new(StatusCode::UNAUTHORIZED, "unauthorized", message);
        problem.challenge = Some(match door {
            Door::Mcp => format!(
                // Clients ask for exactly what stands here; the person may still allow only reading.
                "Bearer resource_metadata=\"{}\", scope=\"{} {}\"",
                api.resource_metadata(),
                tasks::READ,
                tasks::WRITE
            ),
            Door::Rest => "Bearer".into(),
        });
        problem
    }

    pub fn scope(api: &Api) -> Problem {
        let mut problem = Problem::new(
            StatusCode::FORBIDDEN,
            "insufficient_scope",
            "this token only reads (changes need tasks:write), or the person approves its changes themselves: then ask \
             over MCP",
        );
        problem.challenge = Some(format!(
            "Bearer error=\"insufficient_scope\", scope=\"{} {}\", resource_metadata=\"{}\"",
            tasks::READ,
            tasks::WRITE,
            api.resource_metadata()
        ));
        problem
    }

    pub fn of(api: &Api, error: tasks::Error) -> Problem {
        match error {
            tasks::Error::NotFound(what) => Problem::new(StatusCode::NOT_FOUND, "not_found", format!("no such {what}")),
            tasks::Error::Scope => Problem::scope(api),
            tasks::Error::Forbidden(message) => Problem::new(StatusCode::FORBIDDEN, "forbidden", message),
            tasks::Error::Invalid { field, message } => Problem::invalid(&field, message),
            tasks::Error::Conflict(current) => {
                let mut problem = Problem::new(
                    StatusCode::CONFLICT,
                    "version_conflict",
                    format!(
                        "the task changed since version you edited: it is at version {}; read it again and \
                         apply your change to that",
                        current.version
                    ),
                );
                problem.body["error"]["current"] = current.api(&api.hub.config.clock);
                problem
            }
            tasks::Error::EmailTaken => {
                let mut problem = Problem::new(
                    StatusCode::CONFLICT,
                    "email_taken",
                    "another person on this hub has this e-mail",
                );
                problem.body["error"]["field"] = json!("email");
                problem
            }
            tasks::Error::Calendar(trouble) => {
                let (status, code) = match trouble {
                    Trouble::Changed => (StatusCode::CONFLICT, "calendar_conflict"),
                    Trouble::Gone => (StatusCode::NOT_FOUND, "not_found"),
                    Trouble::Denied => (StatusCode::FORBIDDEN, "forbidden"),
                    Trouble::SignIn => (StatusCode::CONFLICT, "calendar_sign_in"),
                    Trouble::Address(_) | Trouble::Away | Trouble::Strange(_) => {
                        (StatusCode::BAD_GATEWAY, "calendar_unavailable")
                    }
                };
                Problem::new(status, code, trouble.text())
            }
            tasks::Error::DefaultList => Problem::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "default_list",
                "a person's default list cannot be deleted",
            ),
            tasks::Error::KeyReused => Problem::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "idempotency_key_reused",
                "this idempotency key was used for a different request",
            ),
            tasks::Error::Db(error) => Problem::from(error),
        }
    }
}

impl From<crate::db::Error> for Problem {
    fn from(error: crate::db::Error) -> Problem {
        // The error's kind only: a query's values may be what a task says.
        tracing::error!("api database: {error}");
        if error.is_unavailable() {
            return Problem::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "try again in a moment");
        }
        Problem::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the hub could not do it")
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let mut response = (self.status, json_body(&self.body)).into_response();
        set_json(&mut response);
        if let Some(challenge) = self.challenge
            && let Ok(value) = HeaderValue::from_str(&challenge)
        {
            response.headers_mut().insert(header::WWW_AUTHENTICATE, value);
        }
        response
    }
}

pub fn json_body(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn set_json(response: &mut Response) {
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

/// A JSON answer.
pub fn reply(status: StatusCode, value: &Value) -> Response {
    let mut response = (status, json_body(value)).into_response();
    set_json(&mut response);
    response
}

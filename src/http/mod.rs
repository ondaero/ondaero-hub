// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's HTTP side: `/v1` for devices (`v1`, `ws`, `files`) and the first hub's requests (`legacy`).
//!
//! Each part is a `Router` of its own, merged in `router`; a dashboard and its API would be one more.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use indexmap::IndexMap;
use serde_json::Value;

use crate::hub::Hub;
use crate::py::{self, Object};

mod attachments;
pub(crate) mod contact;
pub(crate) mod files;
mod legacy;
pub(crate) mod room;
mod transfers;
mod v1;
mod ws;

pub use files::{clean_every_hour, clean_files};

/// A request body read as JSON is at most this big (as aiohttp's default).
pub const BODY_MAX: usize = 1024 * 1024;

pub type AppState = Arc<Hub>;

pub fn router(hub: Arc<Hub>) -> Router {
    Router::new()
        .merge(v1::routes(false))
        .merge(ws::routes())
        .merge(files::routes())
        .merge(attachments::routes())
        .merge(transfers::routes())
        .merge(legacy::routes())
        .fallback(|| async { Failure::status(StatusCode::NOT_FOUND) })
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(hub)
}

/// A cloud hub's device side, without a fallback (it is merged with the API's routes): no first-hub requests, no
/// setup or setup token, and `/healthz` for the platform.
pub fn cloud_routes(hub: Arc<Hub>) -> Router {
    Router::new()
        .merge(v1::routes(true))
        .merge(ws::routes())
        .merge(files::routes())
        .merge(attachments::routes())
        .merge(transfers::routes())
        .route("/healthz", axum::routing::get(healthz))
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .with_state(hub)
}

/// `GET /healthz`: `ok` while the database answers; nothing else.
async fn healthz(axum::extract::State(hub): axum::extract::State<AppState>) -> Answer {
    let st = hub.lock();
    st.store
        .connection()
        .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?;
    Ok("ok".into_response())
}

/// The client a request came from, on a cloud hub (`net::serve_with`): behind the platform's proxy, the address
/// its `X-Forwarded-For` names.
#[derive(Clone, Copy, Debug)]
pub struct ClientIp(pub std::net::IpAddr);

impl ClientIp {
    /// What limits count by: the address, or for IPv6 its /64 (one subscriber's network).
    pub fn key(&self) -> String {
        match self.0 {
            std::net::IpAddr::V4(address) => address.to_string(),
            std::net::IpAddr::V6(address) => {
                let parts = address.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", parts[0], parts[1], parts[2], parts[3])
            }
        }
    }
}

/// Where a request came from (set by `net` for each connection).
#[derive(Clone, Copy, Debug)]
pub struct Peer(pub SocketAddr);

/// An error answer: its status and text, as aiohttp worded it (`"403: Forbidden"` when nothing more is said).
#[derive(Debug)]
pub struct Failure {
    pub status: StatusCode,
    pub text: Option<String>,
    /// A cloud hub's sign-in answers name the error for programs: `{"error": {"code", "message"}}` as JSON then.
    pub code: Option<&'static str>,
}

impl Failure {
    pub fn status(status: StatusCode) -> Failure {
        Failure {
            status,
            text: None,
            code: None,
        }
    }

    pub fn new(status: StatusCode, text: impl Into<String>) -> Failure {
        Failure {
            status,
            text: Some(text.into()),
            code: None,
        }
    }

    /// An error with a stable `code` (`signup_closed`, `wrong_code`, …), answered as JSON.
    pub fn coded(status: StatusCode, code: &'static str, text: impl Into<String>) -> Failure {
        Failure {
            status,
            text: Some(text.into()),
            code: Some(code),
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        if let Some(code) = self.code {
            let mut response =
                json(&serde_json::json!({"error": {"code": code, "message": self.text.unwrap_or_default()}}));
            *response.status_mut() = self.status;
            return response;
        }
        let text = self.text.unwrap_or_else(|| {
            format!(
                "{}: {}",
                self.status.as_u16(),
                self.status.canonical_reason().unwrap_or_default()
            )
        });
        (self.status, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Failure {
        tracing::error!("database: {error}");
        Failure::status(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

pub type Answer = Result<Response, Failure>;

/// A JSON answer, as aiohttp's `json_response` wrote it.
pub fn json(value: &Value) -> Response {
    let mut response = py::dumps(value, true).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

/// The body as a JSON object.
pub fn body(bytes: &[u8]) -> Result<Object, Failure> {
    let text = std::str::from_utf8(bytes).map_err(|_| Failure::new(StatusCode::BAD_REQUEST, "JSON expected"))?;
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(Failure::new(StatusCode::BAD_REQUEST, "JSON object expected")),
        Err(_) => Err(Failure::new(StatusCode::BAD_REQUEST, "JSON expected")),
    }
}

/// The token in `Authorization: Bearer …` (never in an address: addresses get logged).
pub fn bearer(headers: &HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|token| token.trim().to_string())
        .unwrap_or_default()
}

/// The query's values, the first of each name kept (as aiohttp's `dict(request.query)`).
pub fn query(uri: &Uri) -> IndexMap<String, String> {
    let mut values = IndexMap::new();
    for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        values.entry(key.into_owned()).or_insert_with(|| value.into_owned());
    }
    values
}

/// The device whose token the request carries.
pub fn device(hub: &Hub, headers: &HeaderMap) -> Option<crate::store::Device> {
    let token = bearer(headers);
    hub.device_of(&hub.lock(), &token)
}

pub fn authorized(hub: &Hub, headers: &HeaderMap) -> Result<crate::store::Device, Failure> {
    device(hub, headers).ok_or(Failure::status(StatusCode::UNAUTHORIZED))
}

/// The network address a request came from, as limits count it: the client's on a cloud hub (`ClientIp::key`),
/// else the peer's; `?` if neither is known.
pub struct Address(pub String);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for Address {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, _: &S) -> Result<Address, Self::Rejection> {
        if let Some(client) = parts.extensions.get::<ClientIp>() {
            return Ok(Address(client.key()));
        }
        Ok(Address(parts.extensions.get::<Peer>().map_or_else(
            || "?".to_string(),
            |Peer(address)| address.ip().to_canonical().to_string(),
        )))
    }
}

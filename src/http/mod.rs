// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's HTTP side: `/v1` for devices (`v1`, `ws`, `files`) and the first hub's requests (`legacy`).
//!
//! Each part is a `Router` of its own, merged in `router`; a dashboard and its API would be one more.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{DefaultBodyLimit, MatchedPath, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use indexmap::IndexMap;
use serde_json::Value;

use crate::hub::Hub;
use crate::metrics::metrics;
use crate::py::{self, Object};

mod attachments;
pub(crate) mod contact;
pub(crate) mod files;
mod legacy;
pub(crate) mod room;
mod transfers;
mod v1;
mod ws;

pub use files::{FILES_TOTAL, clean_often, expire, sweep};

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
        .layer(middleware::from_fn(watched))
        .with_state(hub)
}

/// Every request: timed, and carried through once begun. A client that goes away in the middle of a change would
/// otherwise stop it between the database and the devices that should hear of it.
pub async fn watched(request: Request, next: Next) -> Response {
    let method = match *request.method() {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PATCH => "PATCH",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        _ => "other",
    };
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("other".to_string(), |path| path.as_str().to_string());
    let from = Instant::now();
    let (parts, body) = request.into_parts();
    let body = Shared(Arc::new(Mutex::new(body)));
    let rest = Shared(Arc::clone(&body.0));
    let response = tokio::spawn(next.run(Request::from_parts(parts, Body::new(body))))
        .await
        .unwrap_or_else(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR).into_response());
    let status = response.status();
    if !status.is_success() && !rest.is_end_stream() {
        rest.read_out().await;
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        metrics().rate_limited.fetch_add(1, Ordering::Relaxed);
    }
    metrics().request(method, &route, status.as_u16(), from.elapsed());
    response
}

/// A refused upload: how much of what is still coming is read before the answer, and for how long. A connection closed
/// with bytes unread is reset, and the answer may be lost with it.
const REST_MAX: usize = 2 * 1024 * 1024;
const REST_FOR: Duration = Duration::from_secs(3);

/// A request's body, still there after its handler dropped it.
struct Shared(Arc<Mutex<Body>>);

impl Shared {
    async fn read_out(mut self) {
        let mut read = 0;
        let _ = tokio::time::timeout(REST_FOR, async {
            while let Some(Ok(frame)) = self.frame().await {
                read += frame.data_ref().map_or(0, Bytes::len);
                if read > REST_MAX {
                    break;
                }
            }
        })
        .await;
    }

    fn body(&self) -> std::sync::MutexGuard<'_, Body> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl HttpBody for Shared {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        std::pin::Pin::new(&mut *self.body()).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.body().is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body().size_hint()
    }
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
pub(crate) async fn healthz(axum::extract::State(hub): axum::extract::State<AppState>) -> Answer {
    hub.db()
        .await?
        .query_row("SELECT 1", (), |row| row.get::<_, i64>(0))
        .await?;
    if hub.stopping() {
        return Err(Failure::status(StatusCode::SERVICE_UNAVAILABLE));
    }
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
    /// In how many seconds asking again may work (429): `Retry-After`, and `retry_after` in a coded error.
    pub retry_after: Option<u64>,
}

impl Failure {
    pub fn status(status: StatusCode) -> Failure {
        Failure {
            status,
            text: None,
            code: None,
            retry_after: None,
        }
    }

    pub fn new(status: StatusCode, text: impl Into<String>) -> Failure {
        Failure {
            status,
            text: Some(text.into()),
            code: None,
            retry_after: None,
        }
    }

    /// An error with a stable `code` (`signup_closed`, `wrong_code`, …), answered as JSON.
    pub fn coded(status: StatusCode, code: &'static str, text: impl Into<String>) -> Failure {
        Failure {
            status,
            text: Some(text.into()),
            code: Some(code),
            retry_after: None,
        }
    }

    /// 429 `rate_limited`: asking again may work in `seconds`.
    pub fn limited(text: impl Into<String>, seconds: u64) -> Failure {
        Failure {
            retry_after: Some(seconds.max(1)),
            ..Failure::coded(StatusCode::TOO_MANY_REQUESTS, "rate_limited", text)
        }
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        if let Some(code) = self.code {
            let mut error = serde_json::json!({"code": code, "message": self.text.unwrap_or_default()});
            if let Some(seconds) = self.retry_after {
                error["retry_after"] = seconds.into();
            }
            let mut response = json(&serde_json::json!({"error": error}));
            *response.status_mut() = self.status;
            if let Some(seconds) = self.retry_after {
                response.headers_mut().insert(header::RETRY_AFTER, seconds.into());
            }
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

impl From<crate::db::Error> for Failure {
    fn from(error: crate::db::Error) -> Failure {
        tracing::error!("database: {error}");
        Failure::status(if error.is_unavailable() {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        })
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

/// The device whose token the request carries. It is looked up on a database connection of its own, given back before
/// anything else is done: an upload holds none while it comes in.
pub async fn authorized(hub: &Hub, headers: &HeaderMap) -> Result<crate::store::Device, Failure> {
    let token = bearer(headers);
    if token.is_empty() {
        return Err(Failure::status(StatusCode::UNAUTHORIZED));
    }
    let device = hub.device_of(&mut hub.db().await?, &token).await?;
    device.ok_or(Failure::status(StatusCode::UNAUTHORIZED))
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

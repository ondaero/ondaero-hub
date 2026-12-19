// SPDX-License-Identifier: GPL-3.0-or-later
//! Calendar providers on this computer, as far as the hub asks them: a CalDAV server and Google. Nobody real is ever
//! invited by a test: the invitations that would have gone out are counted here.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[derive(Default)]
pub struct Dav {
    /// Path to text and version.
    pub events: BTreeMap<String, (String, u64)>,
    pub version: u64,
    pub password: String,
    /// It tells the people of an event itself.
    pub schedules: bool,
    /// Answers 503 to everything.
    pub away: bool,
    /// Takes the next PUT, but the answer is lost.
    pub lose: bool,
    pub reports: usize,
    pub puts: usize,
}

pub type Shared<T> = Arc<Mutex<T>>;

pub fn held<T>(shared: &Shared<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    address
}

/// The server's address; its account is `me@dav.test` with `password`.
pub async fn dav(password: &str) -> (String, Shared<Dav>) {
    let state = Arc::new(Mutex::new(Dav {
        password: password.into(),
        schedules: true,
        ..Dav::default()
    }));
    let router = axum::Router::new().fallback(answer).with_state(Arc::clone(&state));
    (serve(router).await, state)
}

fn multi(items: &[(String, String)]) -> Response {
    let mut out = String::from(
        "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\" \
         xmlns:S=\"http://calendarserver.org/ns/\" xmlns:A=\"http://apple.com/ns/ical/\">",
    );
    for (href, prop) in items {
        out.push_str(&format!(
            "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{prop}</D:prop>\
             <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
        ));
    }
    out.push_str("</D:multistatus>");
    (StatusCode::from_u16(207).unwrap(), out).into_response()
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('\r', "&#13;")
}

async fn answer(
    State(state): State<Shared<Dav>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    use base64::Engine;
    let mut dav = held(&state);
    if dav.away {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let path = uri.path().to_string();
    if path == "/feed.ics" {
        let body: String = dav.events.values().map(|(text, _)| text.as_str()).collect();
        return body.into_response();
    }
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    };
    let pair = base64::engine::general_purpose::STANDARD.encode(format!("me@dav.test:{}", dav.password));
    if header("authorization") != format!("Basic {pair}") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let asked = String::from_utf8_lossy(&body).into_owned();
    let calendar = |path: &str, name: &str, rights: &str| {
        let prop = format!(
            "<D:resourcetype><D:collection/><C:calendar/></D:resourcetype><D:displayname>{name}</D:displayname>\
             <A:calendar-color>#FF8800FF</A:calendar-color><C:supported-calendar-component-set>\
             <C:comp name=\"VEVENT\"/></C:supported-calendar-component-set>\
             <D:current-user-privilege-set>{rights}</D:current-user-privilege-set>"
        );
        (path.to_string(), prop)
    };
    match (method.as_str(), path.as_str()) {
        ("PROPFIND", "/.well-known/caldav") => (StatusCode::MOVED_PERMANENTLY, [("location", "/dav/")]).into_response(),
        ("PROPFIND", "/") => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        ("PROPFIND", "/dav/") => multi(&[(
            path,
            "<D:current-user-principal><D:href>/dav/me/</D:href></D:current-user-principal>".into(),
        )]),
        ("PROPFIND", "/dav/me/") if asked.contains("calendar-home-set") => multi(&[(
            path,
            "<C:calendar-home-set><D:href>/dav/me/cal/</D:href></C:calendar-home-set><C:calendar-user-address-set>\
             <D:href>mailto:me@dav.test</D:href></C:calendar-user-address-set>"
                .into(),
        )]),
        ("PROPFIND", "/dav/me/cal/") => multi(&[
            (path, "<D:resourcetype><D:collection/></D:resourcetype>".into()),
            calendar("/dav/me/cal/work/", "Work", "<D:privilege><D:write/></D:privilege>"),
            calendar("/dav/me/cal/seen/", "Holidays", "<D:privilege><D:read/></D:privilege>"),
        ]),
        ("PROPFIND", _) => {
            let mark = format!("<S:getctag>{path}{}</S:getctag>", dav.version);
            multi(&[(path, mark)])
        }
        ("OPTIONS", _) => {
            let scheduling = if dav.schedules { ", calendar-auto-schedule" } else { "" };
            (StatusCode::OK, [("dav", format!("1, calendar-access{scheduling}"))]).into_response()
        }
        ("REPORT", _) => {
            dav.reports += 1;
            let items = dav.events.iter().filter(|(event, _)| event.starts_with(&path));
            let items: Vec<(String, String)> = items
                .map(|(event, (text, version))| {
                    let prop = format!(
                        "<D:getetag>\"{version}\"</D:getetag><C:calendar-data>{}</C:calendar-data>",
                        escaped(text)
                    );
                    (event.clone(), prop)
                })
                .collect();
            multi(&items)
        }
        ("GET", _) => match dav.events.get(&path) {
            Some((text, version)) => ([("etag", format!("\"{version}\""))], text.clone()).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        ("PUT" | "DELETE", _) => {
            let there = dav.events.get(&path).map(|(_, version)| format!("\"{version}\""));
            let fits = match (header("if-none-match"), header("if-match")) {
                ("*", _) => there.is_none(),
                (_, "") => true,
                (_, etag) => there.as_deref() == Some(etag),
            };
            if !fits || path.starts_with("/dav/me/cal/seen/") {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            dav.version += 1;
            if method == Method::DELETE {
                dav.events.remove(&path);
                return StatusCode::NO_CONTENT.into_response();
            }
            dav.puts += 1;
            let version = dav.version;
            dav.events.insert(path, (asked, version));
            if std::mem::take(&mut dav.lose) {
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
            StatusCode::CREATED.into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(Default)]
pub struct Google {
    pub events: BTreeMap<String, Value>,
    pub version: u64,
    /// The `sendUpdates` of each change.
    pub told: Vec<String>,
    /// The person took the access back.
    pub withdrawn: bool,
}

pub async fn google() -> (String, Shared<Google>) {
    let state = Arc::new(Mutex::new(Google::default()));
    let router = axum::Router::new()
        .fallback(google_answer)
        .with_state(Arc::clone(&state));
    (serve(router).await, state)
}

async fn google_answer(
    State(state): State<Shared<Google>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut google = held(&state);
    let json_of = |value: Value| axum::Json(value).into_response();
    let path = uri.path().to_string();
    if path == "/token" {
        let form = String::from_utf8_lossy(&body).into_owned();
        assert!(form.contains("client_id=client") && form.contains("client_secret=client+secret"));
        if google.withdrawn {
            return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
        }
        if form.contains("grant_type=authorization_code") {
            assert!(form.contains("code=good") && form.contains("code_verifier="));
            return json_of(json!({"refresh_token": "refresh", "access_token": "x", "scope":
                "https://www.googleapis.com/auth/calendar.calendarlist.readonly https://www.googleapis.com/auth/calendar.events"}));
        }
        assert!(form.contains("refresh_token=refresh"));
        return json_of(json!({"access_token": "access", "expires_in": 3600}));
    }
    if headers.get("authorization").and_then(|value| value.to_str().ok()) != Some("Bearer access") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if path == "/users/me/calendarList" {
        return json_of(
            json!({"items": [{"id": "me@google.test", "summary": "Mine", "primary": true,
            "accessRole": "owner", "timeZone": "Europe/Kyiv", "backgroundColor": "#112233"}]}),
        );
    }
    let query = uri.query().unwrap_or_default().to_string();
    let list = "/calendars/me@google.test/events";
    let shown = path.replace("%40", "@");
    let Some(rest) = shown.strip_prefix(list) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let id = rest.trim_start_matches('/').to_string();
    if method == Method::GET && id.is_empty() {
        let etag = format!("\"l{}\"", google.version);
        if headers.get("if-none-match").and_then(|value| value.to_str().ok()) == Some(&etag) {
            return StatusCode::NOT_MODIFIED.into_response();
        }
        assert!(query.contains("singleEvents=true"), "{query}");
        return json_of(json!({"etag": etag, "items": google.events.values().collect::<Vec<_>>()}));
    }
    if method == Method::GET {
        return google
            .events
            .get(&id)
            .map_or(StatusCode::NOT_FOUND.into_response(), |event| json_of(event.clone()));
    }
    let told = if query.contains("sendUpdates=all") {
        "all"
    } else {
        "none"
    };
    let given: Value = serde_json::from_slice(&body).unwrap_or_default();
    let id = if id.is_empty() {
        given["id"].as_str().unwrap().to_string()
    } else {
        id
    };
    let there = google.events.get(&id).cloned();
    if method == Method::POST && there.is_some() {
        return StatusCode::CONFLICT.into_response();
    }
    if let Some(etag) = headers.get("if-match")
        && there.as_ref().map(|event| event["etag"].clone()) != Some(json!(etag.to_str().unwrap()))
    {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    google.version += 1;
    google.told.push(told.into());
    if method == Method::DELETE {
        google.events.remove(&id);
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut event = there.unwrap_or_else(|| json!({"id": id, "organizer": {"email": "me@google.test", "self": true}}));
    for (key, value) in given.as_object().unwrap() {
        event[key] = value.clone();
    }
    event["etag"] = json!(format!("\"{}\"", google.version));
    google.events.insert(id, event.clone());
    json_of(event)
}

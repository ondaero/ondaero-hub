// SPDX-License-Identifier: GPL-3.0-or-later
//! The OAuth 2.1 server MCP clients sign in with (MCP authorization, 2026-07-28), and the protected resource's
//! metadata that points them to it.
//!
//! - Clients: a Client ID Metadata Document (the `client_id` is its https address) or one registered by
//!   `POST /oauth/register` (dynamic registration, still used by many clients). Public clients only, PKCE S256.
//! - Signing in: the person pastes a sign-in code (`ondaero-hub signin-code`, ten minutes, once) or an API
//!   token. Changes are allowed only if the person ticks it and the code or token itself allows them.
//! - Access tokens last an hour and are for this MCP server only (their `resource`); refresh tokens a month,
//!   replaced at each use. All are kept only as their SHA-256.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::db::{Db, OptionalExtension};
use crate::params;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use base64::Engine;
use indexmap::IndexMap;
use ring::digest::{SHA256, digest as sha256};
use serde_json::{Value, json};

use super::{Api, reply};
use crate::store::{digest, now_ms};
use crate::tasks::{self, Actor};

const CODE_LIFE: Duration = Duration::from_secs(60);
const ACCESS_LIFE_MS: i64 = 3600 * 1000;
const REFRESH_LIFE_MS: i64 = 30 * 24 * 3600 * 1000;
const SIGNIN_LIFE_MS: i64 = 10 * 60 * 1000;
const CLIENTS_MAX: i64 = 200;
const FAILURES_MAX: usize = 10;
const FAILURES_WINDOW: Duration = Duration::from_secs(600);

/// What lives only while the hub runs: codes on their way to a client, wrong sign-ins, fetched client documents.
#[derive(Default)]
pub struct Memory {
    codes: HashMap<String, Grant>,
    failures: VecDeque<Instant>,
    documents: HashMap<String, (Instant, Client)>,
}

struct Grant {
    user: String,
    client_id: String,
    redirect_uri: String,
    challenge: String,
    scopes: String,
    resource: String,
    until: Instant,
}

#[derive(Clone)]
struct Client {
    id: String,
    name: String,
    redirect_uris: Vec<String>,
}

pub fn routes() -> Router<Arc<Api>> {
    Router::new()
        .route("/.well-known/oauth-protected-resource", get(resource_metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource_metadata))
        .route("/.well-known/oauth-authorization-server", get(server_metadata))
        .route("/oauth/register", post(register))
        .route("/oauth/authorize", get(authorize).post(decide))
        .route("/oauth/token", post(token))
        .route("/oauth/revoke", post(revoke))
}

async fn resource_metadata(State(api): State<Arc<Api>>) -> Response {
    reply(
        StatusCode::OK,
        &json!({
            "resource": api.mcp_url,
            "authorization_servers": [api.public_url],
            "scopes_supported": [tasks::READ, tasks::WRITE],
            "bearer_methods_supported": ["header"],
            "resource_name": "Ondaero tasks",
        }),
    )
}

async fn server_metadata(State(api): State<Arc<Api>>) -> Response {
    let base = &api.public_url;
    reply(
        StatusCode::OK,
        &json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "revocation_endpoint": format!("{base}/oauth/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "revocation_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": [tasks::READ, tasks::WRITE],
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    reply(status, &json!({"error": error, "error_description": description}))
}

fn unavailable() -> Response {
    oauth_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "temporarily_unavailable",
        "try again in a moment",
    )
}

/// A redirect address a client may use: https, or http to this computer (a desktop app's loopback).
fn redirect_allowed(uri: &str) -> bool {
    match url::Url::parse(uri) {
        Ok(url) if url.fragment().is_none() => match url.scheme() {
            "https" => true,
            "http" => matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
            // An app's own scheme (claude://, cursor://…): not a web page, so not one an attacker serves.
            scheme => !["javascript", "data", "file", "vbscript", "about", "blob"].contains(&scheme),
        },
        _ => false,
    }
}

/// `given` is one of the client's addresses (on this computer any port will do, as RFC 8252 says).
fn redirect_matches(client: &Client, given: &str) -> bool {
    let loopback_any_port = |registered: &str| {
        let (Ok(a), Ok(b)) = (url::Url::parse(registered), url::Url::parse(given)) else {
            return false;
        };
        a.scheme() == "http"
            && b.scheme() == "http"
            && matches!(a.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
            && a.host_str() == b.host_str()
            && a.path() == b.path()
            && a.query() == b.query()
    };
    client
        .redirect_uris
        .iter()
        .any(|registered| registered == given || loopback_any_port(registered))
}

async fn register(State(api): State<Arc<Api>>, bytes: Bytes) -> Response {
    let Ok(Value::Object(asked)) = serde_json::from_slice::<Value>(&bytes) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "a JSON object is expected",
        );
    };
    let uris: Vec<String> = match asked.get("redirect_uris") {
        Some(Value::Array(uris)) if !uris.is_empty() && uris.len() <= 10 => {
            uris.iter().filter_map(Value::as_str).map(str::to_string).collect()
        }
        _ => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uris: 1 to 10 addresses",
            );
        }
    };
    if uris.iter().any(|uri| !redirect_allowed(uri) || uri.len() > 500) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "a redirect address is not allowed",
        );
    }
    if let Some(method) = asked.get("token_endpoint_auth_method").and_then(Value::as_str)
        && method != "none"
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "only public clients (token_endpoint_auth_method none)",
        );
    }
    let name = crate::py::clean(
        asked.get("client_name").and_then(Value::as_str).unwrap_or("MCP client"),
        80,
    );
    let id = format!("odc_{}", crate::random::token_urlsafe(16));
    let now = now_ms();
    {
        let Ok(mut db) = api.hub.db().await else {
            return unavailable();
        };
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM oauth_clients", (), |row| row.get(0))
            .await
            .unwrap_or(CLIENTS_MAX);
        if count >= CLIENTS_MAX {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "too many clients registered",
            );
        }
        let stored = db
            .execute(
                "INSERT INTO oauth_clients (client_id, name, redirect_uris, created_ms) VALUES (?, ?, ?, ?)",
                params![id, name, serde_json::to_string(&uris).unwrap_or_default(), now],
            )
            .await;
        if stored.is_err() {
            return oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "not stored");
        }
    }
    reply(
        StatusCode::CREATED,
        &json!({
            "client_id": id,
            "client_id_issued_at": now / 1000,
            "client_name": name,
            "redirect_uris": uris,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }),
    )
}

/// A client by its id: registered here, or its metadata document fetched (and kept five minutes).
async fn client(api: &Api, client_id: &str) -> Result<Client, String> {
    if client_id.starts_with("https://") {
        if let Some((at, client)) = api.memory().documents.get(client_id)
            && at.elapsed() < Duration::from_secs(300)
        {
            return Ok(client.clone());
        }
        let document = super::fetch::json(client_id)
            .await
            .map_err(|why| format!("the client's metadata document: {why}"))?;
        if document.get("client_id").and_then(Value::as_str) != Some(client_id) {
            return Err("the client's metadata document names another client_id".into());
        }
        let redirect_uris: Vec<String> = document
            .get("redirect_uris")
            .and_then(Value::as_array)
            .map(|uris| uris.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if redirect_uris.is_empty() || redirect_uris.iter().any(|uri| !redirect_allowed(uri)) {
            return Err("the client's metadata document has no allowed redirect_uris".into());
        }
        let name = crate::py::clean(
            document.get("client_name").and_then(Value::as_str).unwrap_or(client_id),
            80,
        );
        let client = Client {
            id: client_id.into(),
            name,
            redirect_uris,
        };
        let mut memory = api.memory();
        if memory.documents.len() > 100 {
            memory.documents.clear();
        }
        memory
            .documents
            .insert(client_id.into(), (Instant::now(), client.clone()));
        return Ok(client);
    }
    let mut db = api.hub.db().await.map_err(|_| "the database".to_string())?;
    let found: Option<(String, String)> = db
        .query_row(
            "SELECT name, redirect_uris FROM oauth_clients WHERE client_id = ?",
            [client_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await
        .optional()
        .map_err(|_| "the database".to_string())?;
    let (name, uris) = found.ok_or("this client is not registered")?;
    Ok(Client {
        id: client_id.into(),
        name,
        redirect_uris: serde_json::from_str(&uris).unwrap_or_default(),
    })
}

/// The request's parameters (the query, or the form posted back).
type Params = IndexMap<String, String>;

fn form(bytes: &[u8]) -> Params {
    let mut values = Params::new();
    for (key, value) in form_urlencoded::parse(bytes) {
        values.entry(key.into_owned()).or_insert_with(|| value.into_owned());
    }
    values
}

fn param<'a>(params: &'a Params, key: &str) -> &'a str {
    params.get(key).map_or("", String::as_str)
}

/// What a valid authorization request asks for.
struct Asked {
    client: Client,
    redirect_uri: String,
    state: String,
    challenge: String,
    write: bool,
    resource: String,
}

/// Checks an authorization request. Before the redirect address is known good, a failure is a page here;
/// after, it goes back to the client.
async fn asked(api: &Api, params: &Params) -> Result<Asked, Response> {
    let client = client(api, param(params, "client_id"))
        .await
        .map_err(|why| page_error(&format!("This app could not be checked: {why}.")))?;
    let redirect_uri = param(params, "redirect_uri").to_string();
    if !redirect_matches(&client, &redirect_uri) {
        return Err(page_error(
            "This app asked to come back to an address it did not register.",
        ));
    }
    let state = param(params, "state").to_string();
    let back = |error: &str, description: &str| {
        to_client(
            &redirect_uri,
            &[("error", error), ("error_description", description), ("state", &state)],
            api,
        )
    };
    if param(params, "response_type") != "code" {
        return Err(back("unsupported_response_type", "only code"));
    }
    let challenge = param(params, "code_challenge").to_string();
    if param(params, "code_challenge_method") != "S256" || challenge.len() < 43 || challenge.len() > 128 {
        return Err(back("invalid_request", "PKCE with S256 is required"));
    }
    let mut write = false;
    for scope in param(params, "scope").split_whitespace() {
        match scope {
            tasks::READ => {}
            tasks::WRITE => write = true,
            _ => return Err(back("invalid_scope", "tasks:read and tasks:write only")),
        }
    }
    let resource = match param(params, "resource") {
        "" => api.mcp_url.clone(),
        given if given.trim_end_matches('/') == api.mcp_url => api.mcp_url.clone(),
        _ => {
            return Err(back(
                "invalid_target",
                "this server gives tokens only for its own MCP address",
            ));
        }
    };
    Ok(Asked {
        client,
        redirect_uri,
        state,
        challenge,
        write,
        resource,
    })
}

fn to_client(redirect_uri: &str, pairs: &[(&str, &str)], api: &Api) -> Response {
    let Ok(mut url) = url::Url::parse(redirect_uri) else {
        return page_error("This app's address is not valid.");
    };
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in pairs {
            if !value.is_empty() {
                query.append_pair(key, value);
            }
        }
        query.append_pair("iss", &api.public_url);
    }
    Redirect::to(url.as_str()).into_response()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(body: &str, status: StatusCode) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\"><title>Ondaero Hub</title><style>\
         body{{font:16px/1.5 system-ui,sans-serif;max-width:30rem;margin:3rem auto;padding:0 1rem;color:#222}}\
         input[type=password]{{width:100%;padding:.5rem;font:inherit;box-sizing:border-box}}\
         button{{font:inherit;padding:.5rem 1rem;margin:.5rem .5rem 0 0}}.muted{{color:#666;font-size:.9rem}}\
         @media(prefers-color-scheme:dark){{body{{background:#111;color:#eee}}.muted{{color:#aaa}}}}\
         </style></head><body>{body}</body></html>"
    );
    let mut response = (status, Html(html)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

fn page_error(message: &str) -> Response {
    page(
        &format!("<h1>Ondaero Hub</h1><p>{}</p>", escape(message)),
        StatusCode::BAD_REQUEST,
    )
}

fn sign_in_page(asked: &Asked, params: &Params, problem: Option<&str>) -> Response {
    let hidden: String = [
        "response_type",
        "client_id",
        "redirect_uri",
        "state",
        "code_challenge",
        "code_challenge_method",
        "scope",
        "resource",
    ]
    .iter()
    .map(|key| {
        format!(
            "<input type=\"hidden\" name=\"{key}\" value=\"{}\">",
            escape(param(params, key))
        )
    })
    .collect();
    let host = url::Url::parse(&asked.redirect_uri)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    let write = if asked.write {
        "<p><label><input type=\"checkbox\" name=\"allow_write\" value=\"1\"> Also allow it to <b>change</b> tasks \
         (create, edit, complete, plan, remind). Without this it can only read.</label></p>"
    } else {
        ""
    };
    let problem = problem
        .map(|text| format!("<p style=\"color:#c00\">{}</p>", escape(text)))
        .unwrap_or_default();
    page(
        &format!(
            "<h1>Connect to Ondaero</h1><p><b>{}</b> asks to read your Ondaero tasks.</p>\
             <p class=\"muted\">It will come back to {}.</p>{problem}\
             <form method=\"post\" action=\"/oauth/authorize\">{hidden}\
             <p><label>Sign-in code or API token<br><input type=\"password\" name=\"credential\" \
             autocomplete=\"off\" required autofocus></label></p>\
             <p class=\"muted\">Get a code on the hub's computer: <code>ondaero-hub signin-code</code> \
             (add <code>--write</code> to let it allow changes).</p>{write}\
             <button name=\"decision\" value=\"allow\">Allow</button>\
             <button name=\"decision\" value=\"deny\" formnovalidate>Deny</button></form>",
            escape(&asked.client.name),
            escape(&host)
        ),
        StatusCode::OK,
    )
}

async fn authorize(State(api): State<Arc<Api>>, uri: Uri) -> Response {
    let params = crate::http::query(&uri);
    match asked(&api, &params).await {
        Ok(asked) => sign_in_page(&asked, &params, None),
        Err(response) => response,
    }
}

/// The person who signs in with `credential`, and whether it lets them allow changes.
async fn credential_user(db: &mut Db, credential: &str) -> crate::db::Result<Option<(String, bool)>> {
    let credential = credential.trim();
    if credential.starts_with("odt_") {
        return Ok(tasks::token_user(db, credential)
            .await
            .map_err(super::super::hub::db_error)?
            .map(|(_, user, write)| (user, write)));
    }
    let normal: String = credential
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|letter| letter.to_ascii_uppercase())
        .collect();
    let found: Option<(String, String, i64)> = db
        .query_row(
            "DELETE FROM signin_codes WHERE code_hash = ? RETURNING user_id, scopes, expires_ms",
            [digest(&normal)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .await
        .optional()?;
    db.execute("DELETE FROM signin_codes WHERE expires_ms < ?", params![now_ms()])
        .await?;
    Ok(found
        .filter(|(_, _, until)| *until > now_ms())
        .map(|(user, scopes, _)| (user, scopes.split(' ').any(|scope| scope == tasks::WRITE))))
}

/// A one-time sign-in code for the authorize page (`ondaero-hub signin-code`).
pub async fn signin_code(db: &mut Db, user: &str, write: bool) -> crate::db::Result<String> {
    const LETTERS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let code: String = (0..10)
        .map(|_| LETTERS[crate::random::below(32) as usize] as char)
        .collect();
    let scopes = if write {
        format!("{} {}", tasks::READ, tasks::WRITE)
    } else {
        tasks::READ.into()
    };
    db.execute(
        "INSERT INTO signin_codes (code_hash, user_id, scopes, expires_ms) VALUES (?, ?, ?, ?)",
        params![digest(&code), user, scopes, now_ms() + SIGNIN_LIFE_MS],
    )
    .await?;
    Ok(format!("{}-{}", &code[..5], &code[5..]))
}

async fn decide(State(api): State<Arc<Api>>, bytes: Bytes) -> Response {
    let params = form(&bytes);
    let asked = match asked(&api, &params).await {
        Ok(asked) => asked,
        Err(response) => return response,
    };
    if param(&params, "decision") != "allow" {
        return to_client(
            &asked.redirect_uri,
            &[
                ("error", "access_denied"),
                ("error_description", "the person said no"),
                ("state", &asked.state),
            ],
            &api,
        );
    }
    {
        let mut memory = api.memory();
        while memory.failures.front().is_some_and(|at| at.elapsed() > FAILURES_WINDOW) {
            memory.failures.pop_front();
        }
        if memory.failures.len() >= FAILURES_MAX {
            return page(
                "<h1>Ondaero Hub</h1><p>Too many wrong codes. Try again in ten minutes.</p>",
                StatusCode::TOO_MANY_REQUESTS,
            );
        }
    }
    let signed = {
        let mut db = match api.hub.db().await {
            Ok(db) => db,
            Err(_) => return unavailable(),
        };
        credential_user(&mut db, param(&params, "credential")).await
    };
    let Ok(Some((user, may_write))) = signed else {
        api.memory().failures.push_back(Instant::now());
        return sign_in_page(
            &asked,
            &params,
            Some("This code or token is not valid (a code works once, for ten minutes)."),
        );
    };
    let wants_write = asked.write && param(&params, "allow_write") == "1";
    if wants_write && !may_write {
        return sign_in_page(
            &asked,
            &params,
            Some(
                "This code or token only reads, so it cannot allow changes: make one with --write, or leave the box unticked.",
            ),
        );
    }
    let scopes = if wants_write {
        format!("{} {}", tasks::READ, tasks::WRITE)
    } else {
        tasks::READ.into()
    };
    let code = crate::random::token_urlsafe(32);
    {
        let mut memory = api.memory();
        memory.codes.retain(|_, grant| grant.until > Instant::now());
        memory.codes.insert(
            digest(&code),
            Grant {
                user,
                client_id: asked.client.id.clone(),
                redirect_uri: asked.redirect_uri.clone(),
                challenge: asked.challenge.clone(),
                scopes,
                resource: asked.resource.clone(),
                until: Instant::now() + CODE_LIFE,
            },
        );
    }
    to_client(&asked.redirect_uri, &[("code", &code), ("state", &asked.state)], &api)
}

async fn issue(db: &mut Db, user: &str, client: &str, scopes: &str, resource: &str) -> crate::db::Result<Value> {
    let now = now_ms();
    db.execute("DELETE FROM oauth_tokens WHERE expires_ms < ?", [now])
        .await?;
    let access = format!("oda_{}", crate::random::token_urlsafe(32));
    let refresh = format!("odr_{}", crate::random::token_urlsafe(32));
    for (token, kind, life) in [
        (&access, "access", ACCESS_LIFE_MS),
        (&refresh, "refresh", REFRESH_LIFE_MS),
    ] {
        db.execute(
            "INSERT INTO oauth_tokens (token_hash, kind, user_id, client_id, scopes, resource, expires_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![digest(token), kind, user, client, scopes, resource, now + life],
        )
        .await?;
    }
    Ok(json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": ACCESS_LIFE_MS / 1000,
        "refresh_token": refresh,
        "scope": scopes,
    }))
}

async fn token(State(api): State<Arc<Api>>, headers: HeaderMap, bytes: Bytes) -> Response {
    let form_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"));
    if !form_type {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "a form (application/x-www-form-urlencoded)",
        );
    }
    let params = form(&bytes);
    let client_id = param(&params, "client_id");
    match param(&params, "grant_type") {
        "authorization_code" => {
            let grant = api.memory().codes.remove(&digest(param(&params, "code")));
            let Some(grant) = grant.filter(|grant| grant.until > Instant::now()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "the code is unknown, used or expired",
                );
            };
            if grant.client_id != client_id || grant.redirect_uri != param(&params, "redirect_uri") {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "another client or redirect_uri",
                );
            }
            let verifier = param(&params, "code_verifier");
            let computed =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha256(&SHA256, verifier.as_bytes()).as_ref());
            if verifier.len() < 43 || computed != grant.challenge {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "the PKCE verifier does not match",
                );
            }
            let resource = param(&params, "resource").trim_end_matches('/');
            if !resource.is_empty() && resource != grant.resource {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_target",
                    "another resource than authorized",
                );
            }
            let Ok(mut db) = api.hub.db().await else {
                return unavailable();
            };
            match issue(&mut db, &grant.user, &grant.client_id, &grant.scopes, &grant.resource).await {
                Ok(tokens) => reply(StatusCode::OK, &tokens),
                Err(_) => oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "not stored"),
            }
        }
        "refresh_token" => {
            let Ok(mut db) = api.hub.db().await else {
                return unavailable();
            };
            let hash = digest(param(&params, "refresh_token"));
            let found: Option<(String, String, String, String, i64)> = db
                .query_row(
                    "SELECT user_id, client_id, scopes, resource, expires_ms FROM oauth_tokens \
                     WHERE token_hash = ? AND kind = 'refresh'",
                    [&hash],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .await
                .optional()
                .unwrap_or(None);
            let Some((user, client, scopes, resource, until)) = found.filter(|found| found.4 > now_ms()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "the refresh token is unknown or expired",
                );
            };
            let _ = until;
            if client != client_id {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "another client");
            }
            // Narrower scopes may be asked; never more.
            let scopes = match param(&params, "scope") {
                "" => scopes,
                asked => {
                    if asked
                        .split_whitespace()
                        .any(|scope| !scopes.split(' ').any(|had| had == scope))
                    {
                        return oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", "more than was granted");
                    }
                    asked.split_whitespace().collect::<Vec<_>>().join(" ")
                }
            };
            // Used once: of two requests with it at once, one gets the new pair.
            if db
                .execute("DELETE FROM oauth_tokens WHERE token_hash = ?", [&hash])
                .await
                .ok()
                != Some(1)
            {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "the refresh token was used");
            }
            match issue(&mut db, &user, &client, &scopes, &resource).await {
                Ok(tokens) => reply(StatusCode::OK, &tokens),
                Err(_) => oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "not stored"),
            }
        }
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "authorization_code or refresh_token",
        ),
    }
}

/// RFC 7009: the token is forgotten (an unknown one too: the answer does not tell).
async fn revoke(State(api): State<Arc<Api>>, bytes: Bytes) -> Response {
    let params = form(&bytes);
    let Ok(mut db) = api.hub.db().await else {
        return unavailable();
    };
    let _ = db
        .execute(
            "DELETE FROM oauth_tokens WHERE token_hash = ?",
            [digest(param(&params, "token"))],
        )
        .await;
    StatusCode::OK.into_response()
}

/// Whose an MCP client's access token is, if it is valid and was issued for `resource`.
pub async fn access(db: &mut Db, token: &str, resource: &str) -> crate::db::Result<Option<Actor>> {
    let found: Option<(String, String, String, String, i64)> = db
        .query_row(
            "SELECT user_id, client_id, scopes, resource, expires_ms FROM oauth_tokens WHERE token_hash = ? AND kind = 'access'",
            [digest(token)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).await
        .optional()?;
    Ok(found
        .filter(|(_, _, _, audience, until)| audience == resource && *until > now_ms())
        .map(|(user, client, scopes, _, _)| Actor {
            principal: format!(
                "oauth:{}:{user}",
                hex::encode(&sha256(&SHA256, client.as_bytes()).as_ref()[..8])
            ),
            user_id: user,
            write: scopes.split(' ').any(|scope| scope == tasks::WRITE),
        }))
}

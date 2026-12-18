// SPDX-License-Identifier: GPL-3.0-or-later
//! Files offered to other people (`crate::transfers`), for devices. Everything about someone else's transfer answers
//! as for an unknown one.

use std::path::PathBuf;

use axum::Router;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use serde_json::json;

use super::files::{FILE_MAX, file_name, served, too_large};
use super::{Answer, AppState, Failure, authorized, json, query, room};
use crate::hub::{Hub, State as HubState};
use crate::transfers::{self, PAIR_MAX, PERSON_MAX};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/transfers",
            get(listed).merge(post(offer).layer(DefaultBodyLimit::disable())),
        )
        .route("/v1/transfers/{id}/content", get(content))
        .route("/v1/transfers/{id}/{action}", post(act))
        .route("/v1/transfer-blocks", get(blocks))
        .route("/v1/transfer-blocks/{person}", delete(unblock))
}

fn unknown() -> Failure {
    Failure::coded(StatusCode::NOT_FOUND, "not_found", "no such transfer")
}

fn folder(hub: &Hub) -> Result<PathBuf, Failure> {
    let folder = hub
        .config
        .data_dir
        .as_deref()
        .ok_or(Failure::status(StatusCode::NOT_FOUND))?
        .join("transfers");
    std::fs::create_dir_all(&folder).map_err(|_| Failure::status(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(folder)
}

/// A name that shows as it is: no control characters, and none that turn the text round (`photoexe.jpg` for
/// `photogpj.exe`).
fn shown_name(raw: &str) -> String {
    let hidden = |ch: char| {
        ch.is_control()
            || matches!(ch, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let plain: String = raw.chars().filter(|ch| !hidden(*ch)).collect();
    file_name(&plain)
}

async fn listed(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    let device = authorized(&hub, &headers)?;
    let st = hub.lock();
    let found = transfers::list(st.store.connection(), &device.user_id)?;
    Ok(json(&json!({"transfers": found})))
}

/// Whether `from` may offer `to` one more file now.
fn may_offer(st: &HubState, from: &str, to: &str) -> Result<(), Failure> {
    let db = st.store.connection();
    if from == to {
        return Err(Failure::coded(
            StatusCode::BAD_REQUEST,
            "invalid",
            "your own devices get files with /v1/files",
        ));
    }
    if !transfers::connected(db, from, to)? {
        return Err(Failure::coded(StatusCode::NOT_FOUND, "not_found", "no such person"));
    }
    if transfers::blocked(db, to, from)? {
        return Err(Failure::coded(
            StatusCode::FORBIDDEN,
            "blocked",
            "this person takes no files from you",
        ));
    }
    let (pair, all) = transfers::waiting(db, from, to)?;
    if pair >= PAIR_MAX || all >= PERSON_MAX {
        return Err(Failure::coded(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many",
            "too many files wait for this person's answer",
        ));
    }
    Ok(())
}

/// `POST /v1/transfers?to=<person>&name=<name>`, the body the file: offered once it is all here.
async fn offer(State(hub): State<AppState>, request: Request) -> Answer {
    let device = authorized(&hub, request.headers())?;
    let folder = folder(&hub)?;
    let asked = query(request.uri());
    let to = asked.get("to").cloned().unwrap_or_default();
    let name = shown_name(asked.get("name").map_or("", String::as_str));
    {
        let mut st = hub.lock();
        may_offer(&st, &device.user_id, &to)?;
        if !st.transfers.take(&device.user_id) {
            return Err(Failure::coded(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many",
                "too many files in an hour",
            ));
        }
    }
    let length = room::length_of(&request);
    let room = room::take(&hub, &device.user_id, length, FILE_MAX, true, too_large).await?;
    let id = crate::random::token_urlsafe(18);
    let path = folder.join(&id);
    let partial = room::receive(request, &path, &room, too_large).await?;
    partial.keep()?;
    let offered = || -> Result<_, Failure> {
        let st = hub.lock();
        // Asked again: much may have changed while a big file came in.
        if !st.devices.contains_key(&device.id) || st.disabled.contains(&device.user_id) {
            return Err(Failure::status(StatusCode::UNAUTHORIZED));
        }
        may_offer(&st, &device.user_id, &to)?;
        let db = st.store.connection();
        transfers::add(db, &device.user_id, &to, &id, &name, partial.size, &partial.sha256)?;
        hub.transfer_told(&st, &id);
        let transfer = transfers::get(db, &device.user_id, &id)?.ok_or_else(unknown)?;
        Ok(transfers::wire(db, &transfer, &device.user_id)?)
    };
    match offered() {
        Ok(shown) => Ok((StatusCode::CREATED, json(&shown)).into_response()),
        Err(failure) => {
            let _ = std::fs::remove_file(&path);
            Err(failure)
        }
    }
}

/// `accept`, `decline`, `block` (declines, and takes no more from them) and `received` by the recipient; `cancel` by
/// the sender.
async fn act(
    State(hub): State<AppState>,
    UrlPath((id, action)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let device = authorized(&hub, &headers)?;
    let person = &device.user_id;
    let st = hub.lock();
    let db = st.store.connection();
    let transfer = transfers::get(db, person, &id)?.ok_or_else(unknown)?;
    let here = transfer.device.as_deref() == Some(device.id.as_str());
    if (transfer.from == *person) != (action == "cancel") {
        return Err(unknown());
    }
    let done = match action.as_str() {
        "accept" => {
            if transfer.live() && !transfers::connected(db, &transfer.from, &transfer.to)? {
                hub.transfer_end(&st, &id, "cancelled")?;
            }
            // Said again by the same device: the same answer.
            hub.transfer_accept(&st, &id, &device.id)? || (here && transfer.status == "accepted" && transfer.live())
        }
        "decline" => transfer.status == "offered" && hub.transfer_end(&st, &id, "declined")?,
        "block" => {
            transfers::set_block(db, person, &transfer.from, true)?;
            // Whatever else of theirs is here goes too.
            for other in transfers::waiting_from(db, &transfer.from, person)? {
                hub.transfer_end(&st, &other, "declined")?;
            }
            true
        }
        "received" => {
            here && (transfer.status == "done"
                || (transfer.status == "accepted" && hub.transfer_end(&st, &id, "done")?))
        }
        "cancel" => hub.transfer_end(&st, &id, "cancelled")?,
        _ => return Err(unknown()),
    };
    if !done {
        return Err(Failure::coded(
            StatusCode::CONFLICT,
            "taken",
            "this transfer was answered already, or is over",
        ));
    }
    let transfer = transfers::get(db, person, &id)?.ok_or_else(unknown)?;
    Ok(json(&transfers::wire(db, &transfer, person)?))
}

/// The file, to the device that said yes, while the two still share a space or a board.
async fn content(State(hub): State<AppState>, UrlPath(id): UrlPath<String>, headers: HeaderMap, uri: Uri) -> Answer {
    let device = authorized(&hub, &headers)?;
    let transfer = {
        let st = hub.lock();
        let db = st.store.connection();
        let found = transfers::get(db, &device.user_id, &id)?.ok_or_else(unknown)?;
        if found.to != device.user_id
            || found.device.as_deref() != Some(device.id.as_str())
            || found.status != "accepted"
            || !found.live()
            || !transfers::connected(db, &found.from, &found.to)?
        {
            return Err(unknown());
        }
        found
    };
    // The id is one the hub made (it was found in the database): nothing reaches out of the folder.
    let path = folder(&hub)?.join(&transfer.id);
    if !path.is_file() {
        return Err(unknown());
    }
    let mut response = served(path, headers, uri).await;
    let disposition = format!("attachment; filename*=UTF-8''{}", crate::py::quote(&transfer.name));
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn blocks(State(hub): State<AppState>, headers: HeaderMap) -> Answer {
    let device = authorized(&hub, &headers)?;
    let st = hub.lock();
    let people = transfers::blocks(st.store.connection(), &device.user_id)?;
    Ok(json(&json!({"people": people})))
}

async fn unblock(State(hub): State<AppState>, UrlPath(person): UrlPath<String>, headers: HeaderMap) -> Answer {
    let device = authorized(&hub, &headers)?;
    let st = hub.lock();
    if !transfers::set_block(st.store.connection(), &device.user_id, &person, false)? {
        return Err(Failure::coded(StatusCode::NOT_FOUND, "not_found", "no such person"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::shown_name;

    #[test]
    fn a_name_cannot_hide_what_it_is() {
        assert_eq!(shown_name("photo\u{202e}gpj.exe"), "photogpj.exe");
        assert_eq!(shown_name("a\r\nb\u{0}.txt"), "ab.txt");
        assert_eq!(shown_name("\u{202e}../../отчёт.pdf"), "отчёт.pdf");
    }
}

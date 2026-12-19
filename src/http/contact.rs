// SPDX-License-Identifier: GPL-3.0-or-later
//! Only the hosted website can submit feedback. Never send mail to a visitor-supplied address.
use super::{Address, AppState};
use crate::joining::Window;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub(crate) fn routes(hub: AppState, public_url: &str) -> Router {
    if public_url != "https://hub.ondaero.com" {
        return Router::new();
    }
    let limits = Arc::new(Mutex::new((Window::new(3, 3600), Window::new(30, 3600))));
    Router::new()
        .route("/v1/contact", post(contact))
        .layer(DefaultBodyLimit::max(16384))
        .with_state((hub, limits))
}

type Limits = Arc<Mutex<(Window, Window)>>;

async fn contact(
    State((hub, limits)): State<(AppState, Limits)>,
    Address(ip): Address,
    headers: HeaderMap,
    Json(data): Json<Value>,
) -> StatusCode {
    if !matches!(
        headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()),
        Some("https://ondaero.com" | "https://app.ondaero.com" | "https://hub.ondaero.com")
    ) {
        return StatusCode::FORBIDDEN;
    }
    let subject = match data["topic"].as_str() {
        Some("support") => "Ondaero website / Support",
        Some("privacy") => "Ondaero website / Privacy",
        Some("project") => "Ondaero website / Project",
        _ => return StatusCode::BAD_REQUEST,
    };
    let raw_email = data["email"].as_str().unwrap_or_default();
    let email = raw_email.trim();
    // Use the form field only. The visitor's message must never supply mail headers.
    let Ok(reply_to) = email.parse::<lettre::Address>() else {
        return StatusCode::BAD_REQUEST;
    };
    let message = data["message"].as_str().unwrap_or_default().trim();
    if raw_email.chars().any(char::is_control)
        || crate::tasks::clean_email(email).is_none()
        || message.is_empty()
        || message.chars().count() > 3000
        || message
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        || data["website"].as_str() != Some("")
    {
        return StatusCode::BAD_REQUEST;
    }
    {
        let mut rate = limits.lock().expect("contact limits");
        if !rate.0.take(&ip) || !rate.1.take("total") {
            return StatusCode::TOO_MANY_REQUESTS;
        }
    }
    let body = format!("Unverified visitor email: {email}\n\n{message}");
    if hub.send_mail_with_reply_to("info@ondaero.com", subject, &body, Some(reply_to)) {
        StatusCode::ACCEPTED
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

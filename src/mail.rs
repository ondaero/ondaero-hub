// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's mail through the host's SMTP (`ONDAERO_HUB_SMTP_*`), off unless set: workspace invitations
//! (docs/workspace-email.md), invitations of new people and sign-in codes. Messages go to a small queue and are
//! sent in the background; nothing logs an address, a code or a message.
use crate::hub::Hub;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Attachment, Mailbox, MultiPart, header::ContentType},
    transport::smtp::authentication::Credentials,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

fn setting(name: &str) -> Option<String> {
    std::env::var(format!("ONDAERO_HUB_SMTP_{name}"))
        .ok()
        .filter(|v| !v.is_empty())
}

/// The text and its HTML (crate::letter) as alternatives, the HTML's logo inline beside it.
fn letter(subject: &str, text: String) -> MultiPart {
    let html = crate::letter::html(subject, &text);
    let logo = Attachment::new_inline(String::from("logo")).body(
        crate::letter::LOGO.to_vec(),
        ContentType::parse("image/png").expect("a content type"),
    );
    MultiPart::mixed().multipart(
        MultiPart::alternative()
            .singlepart(lettre::message::SinglePart::plain(text))
            .multipart(
                MultiPart::related()
                    .singlepart(lettre::message::SinglePart::html(html))
                    .singlepart(logo),
            ),
    )
}

fn compose(
    builder: lettre::message::MessageBuilder,
    subject: &str,
    text: String,
    reply_to: Option<lettre::Address>,
) -> Result<Message, lettre::error::Error> {
    let builder = builder.subject(subject);
    // Never turn visitor content into invitation links or branded sign-in instructions.
    if let Some(address) = reply_to {
        builder
            .reply_to(Mailbox::new(None, address))
            .header(ContentType::TEXT_PLAIN)
            .header(lettre::message::header::ContentTransferEncoding::Base64)
            .body(text)
    } else {
        builder.multipart(letter(subject, text))
    }
}

pub fn install(hub: &Hub, plain: bool) -> Result<(), &'static str> {
    let Some(host) = setting("HOST") else {
        return Ok(());
    };
    if plain {
        return Err("SMTP invitations require disabling the legacy plain port");
    }
    let from: Mailbox = setting("FROM")
        .ok_or("SMTP_FROM is required")?
        .parse()
        .map_err(|_| "invalid SMTP_FROM")?;
    let mut config = match setting("SECURITY").as_deref().unwrap_or("starttls") {
        "starttls" => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host),
        "implicit" => AsyncSmtpTransport::<Tokio1Executor>::relay(&host),
        // A mail catcher on this computer, for trying a hub locally: never anything but loopback.
        "none" if is_loopback(&host) => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host)),
        "none" => return Err("SMTP_SECURITY none is only for a mail catcher on 127.0.0.1 or localhost"),
        _ => return Err("SMTP_SECURITY must be starttls or implicit"),
    }
    .map_err(|_| "invalid SMTP_HOST or TLS configuration")?;
    if let Some(port) = setting("PORT") {
        config = config.port(port.parse::<u16>().ok().filter(|p| *p > 0).ok_or("invalid SMTP_PORT")?);
    }
    // The password from a file (systemd credentials, Docker secrets) or, where secrets come only as environment
    // variables, from `SMTP_PASSWORD`: one of the two.
    let password = match (setting("PASSWORD_FILE"), setting("PASSWORD")) {
        (Some(_), Some(_)) => return Err("SMTP_PASSWORD_FILE and SMTP_PASSWORD: set only one"),
        (Some(path), None) => {
            let password = std::fs::read_to_string(path).map_err(|_| "could not read SMTP_PASSWORD_FILE")?;
            let password = password.trim_end_matches(['\r', '\n']).to_string();
            if password.is_empty() {
                return Err("SMTP_PASSWORD_FILE is empty");
            }
            Some(password)
        }
        (None, password) => password,
    };
    match (setting("USERNAME"), password) {
        (Some(username), Some(password)) => {
            config = config.credentials(Credentials::new(username, password));
        }
        (None, None) => (),
        _ => return Err("SMTP_USERNAME and its password (SMTP_PASSWORD_FILE or SMTP_PASSWORD) go together"),
    }
    let timeout = Duration::from_secs(15);
    let transport = config.timeout(Some(timeout)).build();
    // A cloud hub mails every sign-in: a longer queue.
    let (tx, mut rx) = mpsc::channel::<Message>(if hub.is_cloud() { 256 } else { 32 });
    // A message to the queue: whether it was taken.
    let queue = Arc::new(
        move |to: &str, subject: &str, text: String, reply_to: Option<lettre::Address>| {
            let Ok(to) = to.parse() else { return false };
            let builder = Message::builder().to(to).from(from.clone());
            let message = compose(builder, subject, text, reply_to);
            let Ok(message) = message else {
                return false;
            };
            tx.try_send(message).is_ok()
        },
    );
    let invites = Arc::clone(&queue);
    if !hub.set_invite_mail_sink(Arc::new(move |address, invite| {
        let mail = crate::letter::workspace_invite(invite);
        invites(address, &mail.subject, mail.text, None)
    })) {
        return Err("SMTP invite provider already configured");
    }
    if !hub.set_mail_sink_with_reply_to(Arc::new(move |to, subject, text, reply_to| {
        queue(to, subject, text.to_string(), reply_to)
    })) {
        return Err("SMTP mail already configured");
    }
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            match tokio::time::timeout(timeout, transport.send(message)).await {
                Ok(Ok(_)) => (),
                Ok(Err(_)) => tracing::warn!("an e-mail was rejected by the SMTP transport"),
                Err(_) => tracing::warn!("the SMTP transport timed out"),
            }
        }
    });
    Ok(())
}

/// A host on this computer: the only place mail may go without TLS.
fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod loopback_tests {
    use super::is_loopback;

    #[test]
    fn only_this_computer_may_take_mail_without_tls() {
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("localhost"));
        assert!(is_loopback("[::1]"));
        assert!(!is_loopback("mail.example.com"));
        assert!(!is_loopback("10.0.0.5"));
    }
}

#[cfg(test)]
mod letter_tests {
    use super::*;

    #[test]
    fn contact_mail_preserves_utf8_in_plain_text() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let text = "Unverified visitor email: test@example.org\n\nПроверка связи. Ёж, їжак, café 🌊 <b>текст</b>";
        let subject = "Ondaero website / Support";
        let builder = Message::builder()
            .to("inbox@example.org".parse().unwrap())
            .from("noreply@example.org".parse().unwrap());
        let message = compose(
            builder,
            subject,
            text.to_owned(),
            Some("test@example.org".parse().unwrap()),
        )
        .unwrap();
        let raw = String::from_utf8(message.formatted()).unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("Content-Type: text/plain; charset=utf-8"), "{headers}");
        assert!(headers.contains("Content-Transfer-Encoding: base64"));
        assert_eq!(headers.matches("Reply-To:").count(), 1);
        assert!(headers.lines().any(|line| line == "Reply-To: test@example.org"));
        assert!(headers.lines().any(|line| line == "To: inbox@example.org"));
        assert!(headers.lines().any(|line| line == "From: noreply@example.org"));
        let decoded = STANDARD.decode(body.lines().collect::<String>()).unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap().replace("\r\n", "\n"), text);
    }

    #[test]
    fn a_mail_has_its_text_its_html_and_the_logo_the_html_shows() {
        let builder = Message::builder()
            .to("someone@example.com".parse().unwrap())
            .from("Ondaero <noreply@example.com>".parse().unwrap());
        let message = compose(
            builder,
            "Your Ondaero sign-in code",
            "Your code:\n\n482913\n".into(),
            None,
        )
        .unwrap();
        let raw = String::from_utf8_lossy(&message.formatted()).to_string();
        for part in [
            "multipart/alternative",
            "text/plain",
            "text/html",
            "multipart/related",
            "image/png",
        ] {
            assert!(raw.contains(part), "{part}");
        }
        assert!(!raw.contains("Reply-To:"));
        assert!(raw.contains("Content-ID: <logo>"));
        assert!(raw.contains("Content-Disposition: inline"));
    }
}

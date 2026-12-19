// SPDX-License-Identifier: GPL-3.0-or-later
//! Ondaero Hub: the one server every device of a person talks to (docs/protocol.md).
//!
//! - `hub`: the devices, their connections and what they share; everything changes through it.
//! - `http`: the HTTP side (`/v1`, the socket, files, the first hub's requests), calling into `hub`.
//! - `net`: listening, TLS with the hub's own certificate (`identity`); `discovery`: the local network.
//! - `transfers`: files people offer each other.
//! - `store`: the SQLite file; `joining`, `pomodoro`: what they say.

pub mod admin;
pub mod api;
pub mod config;
pub mod discovery;
pub mod http;
pub mod hub;
pub mod identity;
pub mod joining;
mod letter;
mod mail;
pub mod net;
pub mod pomodoro;
pub mod py;
pub mod random;
pub mod store;
pub mod tasks;
pub mod transfers;

use std::sync::Arc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL: u32 = 2;

/// Runs the hub until it is told to stop (SIGTERM or Ctrl+C).
pub async fn serve(config: config::Config) -> Result<(), String> {
    let failed = |what: &str| {
        let what = what.to_string();
        move |error: std::io::Error| format!("{what}: {error}")
    };
    if let Some(parent) = config.db.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(failed("the database's folder"))?;
    }
    let store = store::Store::open_in(&config.db, config.mode).map_err(|error| format!("the database: {error}"))?;
    store.claim_mode(config.mode, config.force_mode)?;
    if config.cloud.is_some() {
        return serve_cloud(config, store).await;
    }
    let identity = identity::identity(&config.data_dir.join("tls")).map_err(failed("the certificate"))?;
    let hub = hub::Hub::new(
        store,
        hub::HubConfig {
            name: config.name.clone(),
            tls_port: config.tls_port,
            fingerprint: identity.fingerprint.clone(),
            data_dir: Some(config.data_dir.clone()),
            setup_token: config.setup_token.clone(),
            phone_url: config.phone_url.clone(),
            clock: tasks::Clock::new(&config.time_zone)?,
            cloud: config.cloud.clone(),
        },
    )
    .map_err(|error| format!("the database: {error}"))?;
    hub.configure_hosted_assistant(config.plain_port.is_some())?;
    let router = http::router(Arc::clone(&hub));
    if let Some(port) = config.api_port {
        let listener = net::listen(Some(config.api_bind), port).map_err(failed("the API port"))?;
        let api = api::Api::new(Arc::clone(&hub), &config.public_url, config.api_origins.clone());
        tokio::spawn(net::serve(listener, None, api::router(api)));
        tracing::info!("API and MCP on {}:{port} (as {})", config.api_bind, config.public_url);
    }

    let tls = net::listen(config.bind, config.tls_port).map_err(failed("the TLS port"))?;
    let tls_config = identity.server_config().map_err(failed("TLS"))?;
    tokio::spawn(net::serve(tls, Some(tls_config), router.clone()));
    tracing::info!(
        "listening on port {} (TLS, fingerprint {})",
        config.tls_port,
        identity.fingerprint
    );
    if let Err(reason) = mail::install(&hub, config.plain_port.is_some()) {
        tracing::warn!("mail disabled: {reason}");
    }
    if let Some(port) = config.plain_port {
        let plain = net::listen(config.bind, port).map_err(failed("the plain port"))?;
        tokio::spawn(net::serve(plain, None, router));
        tracing::info!("listening on port {port} (plain, for devices moving over)");
    }
    if let Some(port) = config.discovery_port {
        let host = config
            .bind
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        let socket = tokio::net::UdpSocket::bind((host, port))
            .await
            .map_err(failed("the discovery port"))?;
        tokio::spawn(discovery::run(socket, Arc::clone(&hub)));
    }
    hub.start();
    tokio::spawn(http::clean_every_hour(Some(config.data_dir.clone())));
    tokio::spawn(transfers::sweep(Arc::clone(&hub)));

    tokio::spawn(setup_codes(Arc::clone(&hub), config.data_dir.join("first-code.txt")));

    stopped().await;
    tracing::info!("stopping");
    hub.shutdown();
    // A moment for the goodbyes to go out.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Ok(())
}

/// The port a cloud hub's public address is reached at (443 for `https://` without one).
pub fn public_port(public_url: &str) -> u16 {
    url::Url::parse(public_url)
        .ok()
        .and_then(|url| url.port_or_known_default())
        .unwrap_or(443)
}

/// A cloud hub's one router: the device side and the API on the same port, behind the platform's proxy.
pub fn cloud_router(hub: Arc<hub::Hub>, public_url: &str) -> axum::Router {
    let api = api::Api::new(Arc::clone(&hub), public_url, Vec::new());
    http::cloud_routes(Arc::clone(&hub))
        .merge(http::contact::routes(hub, public_url))
        .merge(api::cloud_routes(api))
        .fallback(|uri: axum::http::Uri| async move {
            if uri.path().starts_with("/api/") {
                api::not_found()
            } else {
                axum::response::IntoResponse::into_response(http::Failure::status(axum::http::StatusCode::NOT_FOUND))
            }
        })
}

/// A cloud hub (`ONDAERO_HUB_MODE=cloud`): plain HTTP on one port behind the platform's TLS proxy, with no
/// certificate of its own, no discovery, no setup code and no protocol 1.
async fn serve_cloud(config: config::Config, store: store::Store) -> Result<(), String> {
    let cloud = config.cloud.clone().ok_or("not a cloud hub")?;
    let hub = hub::Hub::new(
        store,
        hub::HubConfig {
            name: config.name.clone(),
            tls_port: public_port(&cloud.public_url),
            fingerprint: String::new(),
            data_dir: Some(config.data_dir.clone()),
            setup_token: None,
            phone_url: None,
            clock: tasks::Clock::new(&config.time_zone)?,
            cloud: Some(cloud.clone()),
        },
    )
    .map_err(|error| format!("the database: {error}"))?;
    mail::install(&hub, false).map_err(|reason| format!("mail: {reason}"))?;
    let listener = net::listen(config.bind, config.http_port).map_err(|error| format!("the HTTP port: {error}"))?;
    let proxies = Arc::new(cloud.trusted_proxies.clone());
    let router = cloud_router(Arc::clone(&hub), &cloud.public_url);
    tokio::spawn(net::serve_with(listener, None, router, Some(proxies)));
    tracing::info!("cloud hub on port {} (as {})", config.http_port, cloud.public_url);
    match (cloud.admin_port, &cloud.admin_token) {
        (Some(port), Some(token)) => {
            let listener = admin::listen(port).map_err(|error| format!("the operator port: {error}"))?;
            tokio::spawn(net::serve(listener, None, admin::router(Arc::clone(&hub), token)));
            tracing::info!("operator listener on 127.0.0.1:{port}");
        }
        _ => tracing::info!("no operator listener (ONDAERO_HUB_ADMIN_TOKEN is not set)"),
    }
    hub.start();
    tokio::spawn(http::clean_every_hour(Some(config.data_dir.clone())));
    tokio::spawn(transfers::sweep(Arc::clone(&hub)));
    stopped().await;
    tracing::info!("stopping");
    hub.shutdown();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Ok(())
}

async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

mod hosted_openai;

/// While the hub has no devices: its setup code, in the log and in `first-code.txt`, again each time a new one is
/// made (the last ran out after 24 hours). The file goes once a device is in.
async fn setup_codes(hub: Arc<hub::Hub>, path: std::path::PathBuf) {
    let mut shown_last: Option<Option<String>> = None;
    loop {
        let code = hub.first_invite(&mut hub.lock());
        if shown_last.as_ref() != Some(&code) {
            match &code {
                Some(code) => {
                    let shown = joining::shown(code);
                    if let Err(error) = identity::write_private(&path, format!("{shown}\n").as_bytes()) {
                        tracing::warn!("{}: {error}", path.display());
                    }
                    tracing::warn!(
                        "Setup code for Ondaero: {shown} (valid 24 h). In the Ondaero app choose Set up a new hub."
                    );
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
            shown_last = Some(code);
        }
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}

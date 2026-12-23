// SPDX-License-Identifier: GPL-3.0-or-later
//! Ondaero Hub: the one server every device of a person talks to (docs/protocol.md).
//!
//! - `hub`: the devices, their connections and what they share; everything changes through it.
//! - `http`: the HTTP side (`/v1`, the socket, files, the first hub's requests), calling into `hub`.
//! - `net`: listening, TLS with the hub's own certificate (`identity`); `discovery`: the local network.
//! - `transfers`: files people offer each other.
//! - `db`: SQLite or PostgreSQL, behind one connection type; `store`: the schema, devices and values; `tasks`: people,
//!   spaces, lists, tasks. `import`: from a SQLite file to PostgreSQL. `lease`: one hub at a time on one database.
//! - `live`: the sockets' queues and whose turn it is; `storage`: files, in folders or a bucket; `metrics`, `monitor`.
//! - `joining`, `pomodoro`: what they say.

pub mod admin;
pub mod agents;
pub mod api;
pub mod calendar;
pub mod config;
pub mod db;
pub mod discovery;
pub mod http;
pub mod hub;
pub mod identity;
pub mod import;
pub mod joining;
pub mod lease;
mod letter;
pub mod live;
mod mail;
pub mod metrics;
pub mod monitor;
pub mod net;
pub mod pomodoro;
pub mod py;
pub mod random;
mod routines;
pub mod storage;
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
    let monitor = monitor::Monitor::start(&config).map_err(failed("the metrics port"))?;
    // Two hubs on one database would each tell only their own devices, so one works and another waits to take over:
    // before it changes the schema, so never under the feet of the one that works.
    let lease = match &config.postgres {
        Some(postgres) => Some(lease::Lease::take(postgres.settings.clone()).await?),
        None => None,
    };
    let database = open_database(&config).await?;
    database
        .acquire()
        .await
        .map_err(|error| format!("the database: {error}"))?
        .claim_mode(config.mode, config.force_mode)
        .await?;
    if config.cloud.is_some() {
        return serve_cloud(config, database, monitor, lease).await;
    }
    let identity = identity::identity(&config.data_dir.join("tls")).map_err(failed("the certificate"))?;
    let hub = hub::Hub::new(
        database.clone(),
        hub::HubConfig {
            name: config.name.clone(),
            tls_port: config.tls_port,
            fingerprint: identity.fingerprint.clone(),
            data_dir: Some(config.data_dir.clone()),
            s3: config.s3.clone(),
            files_total: config.files_total,
            setup_token: config.setup_token.clone(),
            phone_url: config.phone_url.clone(),
            clock: tasks::Clock::new(&config.time_zone)?,
            cloud: config.cloud.clone(),
            calendar: config.calendars()?,
        },
    )
    .await
    .map_err(|error| format!("the database: {error}"))?;
    hub.configure_hosted_assistant(config.plain_port.is_some())?;
    start_work(&hub).await?;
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
    tokio::spawn(setup_codes(Arc::clone(&hub), config.data_dir.join("first-code.txt")));
    monitor.serving(&hub);
    run(hub, lease, monitor).await
}

/// The hub's database, its schema up to date. One that does not answer yet (both started together) is waited for a
/// little; there is no other to fall back to.
pub async fn open_database(config: &config::Config) -> Result<db::Database, String> {
    let Some(postgres) = &config.postgres else {
        if let Some(parent) = config.db.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|error| format!("the database's folder: {error}"))?;
        }
        return store::open_in(&config.db, config.mode)
            .await
            .map_err(|error| format!("the database: {error}"));
    };
    let migrate = postgres
        .migrate_at_start
        .then(|| postgres.migrate.as_ref().unwrap_or(&postgres.settings));
    let mut tries = 0;
    loop {
        match store::open_postgres(&postgres.settings, migrate, config.mode).await {
            Ok(database) => return Ok(database),
            Err(error) if error.is_unavailable() && tries < 30 => {
                tries += 1;
                tracing::warn!("waiting for the database: {error}");
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            Err(error) => return Err(format!("the database: {error}")),
        }
    }
}

/// What the hub does besides answering.
async fn start_work(hub: &Arc<hub::Hub>) -> Result<(), String> {
    hub.start().await.map_err(|error| format!("the database: {error}"))?;
    tokio::spawn(http::clean_often(Arc::clone(hub)));
    tokio::spawn(transfers::sweep(Arc::clone(hub)));
    tokio::spawn(calendar::keep(Arc::clone(hub)));
    Ok(())
}

/// Until it is told to stop or its lease is lost; then the devices are told to connect again, what is being answered
/// gets a moment, and what is only in memory is written.
async fn run(hub: Arc<hub::Hub>, mut lease: Option<lease::Lease>, monitor: monitor::Monitor) -> Result<(), String> {
    let lost = async {
        match &mut lease {
            Some(lease) => lease.lost().await,
            None => std::future::pending().await,
        }
    };
    let lost = tokio::select! {
        () = stopped() => false,
        () = lost => true,
    };
    tracing::info!("stopping");
    monitor.stopping();
    hub.shutdown().await;
    net::finish(std::time::Duration::from_secs(10)).await;
    if let Some(lease) = lease {
        lease.give_up().await;
    }
    hub.database.close().await;
    if lost {
        return Err("another hub may have taken over this database: this one stops (and may be started again)".into());
    }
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
    let mcp_url = hub.cloud().map(|cloud| cloud.mcp_url.clone());
    let api = api::Api::at(Arc::clone(&hub), public_url, mcp_url, Vec::new());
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
        .layer(axum::middleware::from_fn(http::watched))
}

/// A cloud hub (`ONDAERO_HUB_MODE=cloud`): plain HTTP on one port behind the platform's TLS proxy, with no
/// certificate of its own, no discovery, no setup code and no protocol 1.
async fn serve_cloud(
    config: config::Config,
    database: db::Database,
    monitor: monitor::Monitor,
    lease: Option<lease::Lease>,
) -> Result<(), String> {
    let cloud = config.cloud.clone().ok_or("not a cloud hub")?;
    let hub = hub::Hub::new(
        database.clone(),
        hub::HubConfig {
            name: config.name.clone(),
            tls_port: public_port(&cloud.public_url),
            fingerprint: String::new(),
            data_dir: Some(config.data_dir.clone()),
            s3: config.s3.clone(),
            files_total: config.files_total,
            setup_token: None,
            phone_url: None,
            clock: tasks::Clock::new(&config.time_zone)?,
            cloud: Some(cloud.clone()),
            calendar: config.calendars()?,
        },
    )
    .await
    .map_err(|error| format!("the database: {error}"))?;
    mail::install(&hub, false).map_err(|reason| format!("mail: {reason}"))?;
    start_work(&hub).await?;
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
    monitor.serving(&hub);
    run(hub, lease, monitor).await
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
pub mod work;

/// While the hub has no devices: its setup code, in the log and in `first-code.txt`, again each time a new one is
/// made (the last ran out after 24 hours). The file goes once a device is in.
async fn setup_codes(hub: Arc<hub::Hub>, path: std::path::PathBuf) {
    let mut shown_last: Option<Option<String>> = None;
    loop {
        let code = match hub.db().await {
            Ok(mut db) => hub.first_invite(&mut db).await,
            Err(error) => {
                tracing::warn!("the setup code waits for the database: {error}");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };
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

// SPDX-License-Identifier: GPL-3.0-or-later
//! For the operator's monitoring, on a port of its own (`ONDAERO_HUB_METRICS_PORT`) that is never put on the internet:
//! `/livez` (the process answers), `/readyz` (it serves devices and its database answers), `/metrics` (Prometheus).
//! Nothing here names a person, an address or what anyone wrote.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::config::Config;
use crate::hub::Hub;
use crate::metrics::{gauge, metrics};

/// The database's size and the files' are asked for at most this often.
const SIZES: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Shown {
    hub: OnceLock<Arc<Hub>>,
    stopping: AtomicBool,
    /// Touched by the backup script after each good backup (`ONDAERO_HUB_BACKUP_STAMP`).
    backup: Option<PathBuf>,
    sizes: tokio::sync::Mutex<Option<(Instant, Sizes)>>,
}

#[derive(Clone, Copy, Default)]
struct Sizes {
    database: i64,
    attachments: i64,
    sent: i64,
    transfers: i64,
}

#[derive(Clone)]
pub struct Monitor(Arc<Shown>);

impl Monitor {
    /// Listens from the beginning: a hub that still waits for its database is alive, and not ready.
    pub fn start(config: &Config) -> std::io::Result<Monitor> {
        let backup = crate::config::setting("BACKUP_STAMP", "");
        let monitor = Monitor(Arc::new(Shown {
            backup: (!backup.is_empty()).then(|| PathBuf::from(backup)),
            ..Shown::default()
        }));
        if let Some(port) = config.metrics_port {
            let listener = crate::net::listen(Some(config.metrics_bind), port)?;
            tokio::spawn(crate::net::serve(listener, None, monitor.router()));
            tracing::info!("metrics on {}:{port}", config.metrics_bind);
        }
        Ok(monitor)
    }

    /// One for a hub that already serves (tests).
    pub fn of(hub: &Arc<Hub>) -> Monitor {
        let monitor = Monitor(Arc::default());
        monitor.serving(hub);
        monitor
    }

    pub fn serving(&self, hub: &Arc<Hub>) {
        let _ = self.0.hub.set(Arc::clone(hub));
    }

    pub fn stopping(&self) {
        self.0.stopping.store(true, Ordering::Relaxed);
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/livez", get(|| async { "ok" }))
            .route("/readyz", get(ready))
            .route("/metrics", get(shown))
            .with_state(self.clone())
    }
}

async fn ready(State(monitor): State<Monitor>) -> Response {
    let no = |why: &'static str| (StatusCode::SERVICE_UNAVAILABLE, why).into_response();
    if monitor.0.stopping.load(Ordering::Relaxed) {
        return no("stopping");
    }
    let Some(hub) = monitor.0.hub.get() else {
        return no("starting, or waiting for the database or for another hub to stop");
    };
    let asked = async { hub.db().await?.query_row("SELECT 1", (), |_| Ok(())).await };
    match tokio::time::timeout(Duration::from_secs(3), asked).await {
        Ok(Ok(())) => "ok".into_response(),
        _ => no("the database does not answer"),
    }
}

async fn sizes(hub: &Hub) -> crate::db::Result<Sizes> {
    let mut db = hub.db().await?;
    let database = if db.postgres() {
        "SELECT pg_database_size(current_database())"
    } else {
        "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()"
    };
    let mut sizes = [0; 4];
    for (size, query) in sizes.iter_mut().zip([
        database,
        "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM attachments",
        "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM sent_files",
        "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) FROM transfers WHERE status IN ('offered', 'accepted')",
    ]) {
        *size = db.query_row(query, (), |row| row.get(0)).await?;
    }
    let [database, attachments, sent, transfers] = sizes;
    Ok(Sizes {
        database,
        attachments,
        sent,
        transfers,
    })
}

async fn shown(State(monitor): State<Monitor>) -> Response {
    let mut out = String::new();
    metrics().write(&mut out);
    process(&mut out);
    let ready = monitor.0.hub.get().is_some() && !monitor.0.stopping.load(Ordering::Relaxed);
    gauge(
        &mut out,
        "ondaero_serving",
        "1 while this hub serves devices",
        i64::from(ready),
    );
    if let Some(hub) = monitor.0.hub.get() {
        let (open, idle, most) = hub.database.connections();
        gauge(&mut out, "ondaero_db_connections", "Open database connections", open);
        gauge(
            &mut out,
            "ondaero_db_connections_idle",
            "Database connections nobody uses now",
            idle,
        );
        gauge(
            &mut out,
            "ondaero_db_connections_max",
            "The most database connections",
            most,
        );
        let devices = hub.lock().devices.len();
        gauge(&mut out, "ondaero_devices", "Devices let in", devices);
        let sizes = {
            let mut kept = monitor.0.sizes.lock().await;
            let old = kept.as_ref().is_none_or(|(at, _)| at.elapsed() > SIZES);
            if old {
                let asked = tokio::time::timeout(Duration::from_secs(5), sizes(hub)).await;
                if let Ok(Ok(sizes)) = asked {
                    *kept = Some((Instant::now(), sizes));
                }
            }
            kept.as_ref().map(|(_, sizes)| *sizes)
        };
        if let Some(sizes) = sizes {
            gauge(
                &mut out,
                "ondaero_db_size_bytes",
                "Size of the database",
                sizes.database,
            );
            gauge(
                &mut out,
                "ondaero_attachments_bytes",
                "Bytes of files on tasks",
                sizes.attachments,
            );
            gauge(
                &mut out,
                "ondaero_sent_files_bytes",
                "Bytes of files between a person's devices",
                sizes.sent,
            );
            gauge(
                &mut out,
                "ondaero_transfers_bytes",
                "Bytes of files offered to people",
                sizes.transfers,
            );
        }
    }
    if let Some(stamp) = &monitor.0.backup {
        let at = std::fs::metadata(stamp)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |at| at.as_secs());
        gauge(
            &mut out,
            "ondaero_backup_timestamp_seconds",
            "When the last good backup was made (0: never)",
            at,
        );
    }
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        out,
    )
        .into_response()
}

/// Memory and processor time, under the names Prometheus's own clients use.
#[cfg(target_os = "linux")]
fn process(out: &mut String) {
    // Both in fixed units on every Linux the hub is built for: pages of 4 KiB (16 on some ARM; then this shows a
    // quarter), clock ticks of 10 ms.
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(kib) = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|kib| kib.parse::<u64>().ok())
    {
        gauge(out, "process_resident_memory_bytes", "Resident memory", kib * 1024);
    }
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat")
        && let Some((_, rest)) = stat.rsplit_once(") ")
    {
        let fields: Vec<&str> = rest.split(' ').collect();
        let ticks = |at: usize| fields.get(at).and_then(|text| text.parse::<u64>().ok()).unwrap_or(0);
        let seconds = (ticks(11) + ticks(12)) as f64 / 100.0;
        use std::fmt::Write;
        let _ = writeln!(
            out,
            "# HELP process_cpu_seconds_total Processor time used\n# TYPE process_cpu_seconds_total counter\n\
             process_cpu_seconds_total {seconds}"
        );
    }
    if let Ok(open) = std::fs::read_dir("/proc/self/fd") {
        gauge(out, "process_open_fds", "Open file descriptors", open.count());
    }
}

#[cfg(not(target_os = "linux"))]
fn process(_: &mut String) {}

// SPDX-License-Identifier: GPL-3.0-or-later
//! What the hub counts of itself, for Prometheus (`GET /metrics` on the operator's listener). Counts and times only:
//! no ids, names or addresses.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Upper bounds in seconds.
const BOUNDS: [f64; 15] = [
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

#[derive(Default)]
pub struct Histogram {
    buckets: [AtomicU64; 15],
    count: AtomicU64,
    micros: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, took: Duration) {
        let seconds = took.as_secs_f64();
        if let Some(at) = BOUNDS.iter().position(|bound| seconds <= *bound) {
            self.buckets[at].fetch_add(1, Relaxed);
        }
        self.count.fetch_add(1, Relaxed);
        self.micros.fetch_add(took.as_micros() as u64, Relaxed);
    }

    fn write(&self, out: &mut String, name: &str, labels: &str) {
        let comma = if labels.is_empty() { "" } else { "," };
        let mut total = 0;
        for (bound, bucket) in BOUNDS.iter().zip(&self.buckets) {
            total += bucket.load(Relaxed);
            let _ = writeln!(out, "{name}_bucket{{{labels}{comma}le=\"{bound}\"}} {total}");
        }
        // A request counted between the two reads must not make the last bucket smaller than the one before it.
        let count = self.count.load(Relaxed).max(total);
        let _ = writeln!(out, "{name}_bucket{{{labels}{comma}le=\"+Inf\"}} {count}");
        let braces = if labels.is_empty() {
            String::new()
        } else {
            format!("{{{labels}}}")
        };
        let _ = writeln!(out, "{name}_sum{braces} {}", self.micros.load(Relaxed) as f64 / 1e6);
        let _ = writeln!(out, "{name}_count{braces} {count}");
    }
}

type Requests = BTreeMap<(&'static str, String, u16), Arc<Histogram>>;

#[derive(Default)]
pub struct Metrics {
    pub queries: Histogram,
    /// Waiting for a connection of the pool.
    pub pool_wait: Histogram,
    /// Waiting for the hub's memory.
    pub lock_wait: Histogram,
    /// From a message queued for a socket to it written there.
    pub delivery: Histogram,
    db_errors: Mutex<BTreeMap<&'static str, u64>>,
    http: Mutex<Requests>,
    pub sockets: AtomicI64,
    /// Messages and bytes waiting in all the sockets' queues.
    pub queued: AtomicI64,
    pub queued_bytes: AtomicI64,
    pub sent: AtomicU64,
    pub received: AtomicU64,
    /// Sockets closed because their device did not read fast enough, or sent too much.
    pub slow_closed: AtomicU64,
    pub flooded: AtomicU64,
    pub reminders: AtomicU64,
    pub uploaded: AtomicU64,
    pub downloaded: AtomicU64,
    pub rate_limited: AtomicU64,
}

pub fn metrics() -> &'static Metrics {
    static METRICS: OnceLock<Metrics> = OnceLock::new();
    METRICS.get_or_init(Metrics::default)
}

fn head(out: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

/// One value with its description.
pub fn gauge(out: &mut String, name: &str, help: &str, value: impl std::fmt::Display) {
    head(out, name, "gauge", help);
    let _ = writeln!(out, "{name} {value}");
}

impl Metrics {
    pub fn db_error(&self, kind: &'static str) {
        let mut errors = self.db_errors.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *errors.entry(kind).or_default() += 1;
    }

    /// One request: `route` is the router's pattern (`/v1/joins/{join_id}`), never the path asked for.
    pub fn request(&self, method: &'static str, route: &str, status: u16, took: Duration) {
        let histogram = {
            let mut http = self.http.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(http.entry((method, route.to_string(), status)).or_default())
        };
        histogram.observe(took);
    }

    pub fn write(&self, out: &mut String) {
        let name = "ondaero_http_request_seconds";
        head(out, name, "histogram", "Time to answer a request, by route");
        let http: Vec<_> = {
            let http = self.http.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            http.iter()
                .map(|(key, value)| (key.clone(), Arc::clone(value)))
                .collect()
        };
        for ((method, route, status), histogram) in http {
            let labels = format!("method=\"{method}\",route=\"{route}\",status=\"{status}\"");
            histogram.write(out, name, &labels);
        }
        for (name, histogram, help) in [
            ("ondaero_db_query_seconds", &self.queries, "Time one query took"),
            (
                "ondaero_db_pool_wait_seconds",
                &self.pool_wait,
                "Time waited for a database connection",
            ),
            (
                "ondaero_lock_wait_seconds",
                &self.lock_wait,
                "Time waited for the hub's memory lock",
            ),
            (
                "ondaero_delivery_seconds",
                &self.delivery,
                "From an event queued for a device to it written to its socket",
            ),
        ] {
            head(out, name, "histogram", help);
            histogram.write(out, name, "");
        }
        head(out, "ondaero_db_errors_total", "counter", "Database errors by kind");
        {
            let errors = self.db_errors.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (kind, count) in errors.iter() {
                let _ = writeln!(out, "ondaero_db_errors_total{{kind=\"{kind}\"}} {count}");
            }
        }
        for (name, value, help) in [
            ("ondaero_websockets", &self.sockets, "Open device sockets"),
            (
                "ondaero_queue_messages",
                &self.queued,
                "Messages waiting in the sockets' queues",
            ),
            (
                "ondaero_queue_bytes",
                &self.queued_bytes,
                "Bytes waiting in the sockets' queues",
            ),
        ] {
            gauge(out, name, help, value.load(Relaxed));
        }
        for (name, value, help) in [
            ("ondaero_messages_sent_total", &self.sent, "Messages queued for devices"),
            (
                "ondaero_messages_received_total",
                &self.received,
                "Messages received from devices",
            ),
            (
                "ondaero_slow_sockets_closed_total",
                &self.slow_closed,
                "Sockets closed for not reading fast enough",
            ),
            (
                "ondaero_flooding_sockets_closed_total",
                &self.flooded,
                "Sockets closed for sending too much",
            ),
            ("ondaero_reminders_total", &self.reminders, "Reminders sent"),
            (
                "ondaero_uploaded_bytes_total",
                &self.uploaded,
                "Bytes of files received",
            ),
            (
                "ondaero_downloaded_bytes_total",
                &self.downloaded,
                "Bytes of files served",
            ),
            (
                "ondaero_rate_limited_total",
                &self.rate_limited,
                "Requests refused by a rate limit",
            ),
        ] {
            head(out, name, "counter", help);
            let _ = writeln!(out, "{name} {}", value.load(Relaxed));
        }
    }
}

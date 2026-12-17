// SPDX-License-Identifier: GPL-3.0-or-later
//! How a new device joins: an invite code, a proof of it, and a yes on a device already in.
//!
//! 1. A device already in asks for an invite (`POST /v1/invites`) and shows its code as a QR code or as text.
//! 2. The new device never sends the code. It sends `proof(code, fingerprint)`, the fingerprint being that of the
//!    certificate it sees. A hub in the middle would show another certificate, so the proof would not match, and it
//!    cannot make a proof of its own without the code.
//! 3. The new device shows a check number. The device that invited it shows the same number and asks to allow it.
//!    The first device of an empty hub needs no yes: its code comes from the hub's own console.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use ring::hmac;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::store::Device;

pub const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const CODE_LENGTH: usize = 12;
pub const INVITE_SECONDS: u64 = 600;
pub const JOIN_SECONDS: u64 = 300;
/// Wrong proofs from one address before it waits.
pub const TRIES: usize = 10;
pub const TRIES_SECONDS: u64 = 600;

pub fn new_code() -> String {
    // 32 letters: a byte's low five bits pick one without bias.
    crate::random::bytes(CODE_LENGTH)
        .iter()
        .map(|byte| ALPHABET[usize::from(byte & 31)] as char)
        .collect()
}

/// `ABCDEFGHJKLM` → `ABCD-EFGH-JKLM`.
pub fn shown(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    chars
        .chunks(4)
        .map(|part| part.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// The code as typed, upper case, letters and digits only.
pub fn normal(text: &str) -> String {
    text.to_uppercase().chars().filter(|ch| ch.is_alphanumeric()).collect()
}

/// `hex(HMAC-SHA256(key = normal(code), message = "ondaero-join:" + fingerprint))`.
pub fn proof(code: &str, fingerprint: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, normal(code).as_bytes());
    hex::encode(hmac::sign(&key, format!("ondaero-join:{fingerprint}").as_bytes()))
}

/// Compares without telling by its time how much matched.
pub fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let differ = a.iter().zip(b).fold(0u8, |differ, (x, y)| differ | (x ^ y));
    a.len() == b.len() && std::hint::black_box(differ) == 0
}

#[derive(Clone, Debug)]
pub struct Invite {
    pub code: String,
    /// The device that asked for it (it says yes), or `None` for the hub's own first code.
    pub by: Option<String>,
    pub role: String,
    /// `None`: until it is used (the first code).
    pub until: Option<Instant>,
}

impl Invite {
    pub fn live(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| until > now)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Approved,
    Denied,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Approved => "approved",
            Status::Denied => "denied",
        }
    }
}

pub struct Join {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub platform: String,
    pub app_version: String,
    pub check: String,
    pub by: Option<String>,
    pub role: String,
    pub until: Instant,
    pub status: Status,
    pub token: Option<String>,
    pub device: Option<Device>,
    /// Set once the answer is known.
    pub changed: watch::Sender<bool>,
}

impl Join {
    /// What the device that says yes is shown.
    pub fn request(&self) -> Value {
        let left = self.until.saturating_duration_since(Instant::now()).as_secs_f64();
        json!({
            "t": "join_request",
            "join_id": self.id,
            "name": self.name,
            "kind": self.kind,
            "platform": self.platform,
            "check": self.check,
            "expires_in": crate::py::round(left).max(0),
        })
    }
}

/// Wrong proofs per address: a guesser waits.
#[derive(Default)]
pub struct Tries {
    seen: HashMap<String, Vec<Instant>>,
}

impl Tries {
    pub fn blocked(&mut self, address: &str) -> bool {
        let window = Duration::from_secs(TRIES_SECONDS);
        let now = Instant::now();
        let recent: Vec<Instant> = self
            .seen
            .get(address)
            .map(|times| {
                times
                    .iter()
                    .copied()
                    .filter(|at| now.duration_since(*at) < window)
                    .collect()
            })
            .unwrap_or_default();
        let blocked = recent.len() >= TRIES;
        self.seen.insert(address.to_string(), recent);
        blocked
    }

    pub fn failed(&mut self, address: &str) {
        self.seen.entry(address.to_string()).or_default().push(Instant::now());
        if self.seen.len() > 10_000 {
            self.seen.clear();
        }
    }
}

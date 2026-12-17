// SPDX-License-Identifier: GPL-3.0-or-later
//! How a new device joins: an invite code, a proof of it, and a yes on a device already in.
//!
//! 1. A device already in asks for an invite (`POST /v1/invites`) and shows its code as a QR code or as text.
//! 2. The new device never sends the code. It sends `proof(code, fingerprint)`, the fingerprint being that of the
//!    certificate it sees. A hub in the middle would show another certificate, so the proof would not match, and it
//!    cannot make a proof of its own without the code.
//! 3. The new device shows a check number. The device that invited it shows the same number and asks to allow it.
//!    The first device of an empty hub needs no yes: its code (the setup code, good for 24 hours) comes from the
//!    hub's own log, and `POST /v1/setup` also names the hub and its first person. Nor does a device with a code
//!    that names its person: one e-mailed to them (`POST /v1/email-code`), or an invitation of a new person.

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

/// A code mailed for signing in (`XXXX-XXXX` as shown): eight letters.
pub const EMAIL_CODE_LENGTH: usize = 8;
/// An e-mailed sign-in code lasts this long.
pub const EMAIL_CODE_SECONDS: u64 = 15 * 60;
/// The setup code of a hub with no devices lasts this long from when it was made.
pub const SETUP_CODE_MS: i64 = 24 * 3600 * 1000;
/// E-mailed codes asked for one address in an hour, and from one network address.
pub const EMAIL_CODES_PER_ADDRESS: usize = 3;
pub const EMAIL_CODES_PER_IP: usize = 10;
pub const EMAIL_CODES_SECONDS: u64 = 3600;

pub fn new_code() -> String {
    code_of(CODE_LENGTH)
}

/// `length` letters of `ALPHABET`.
pub fn code_of(length: usize) -> String {
    // 32 letters: a byte's low five bits pick one without bias.
    crate::random::bytes(length)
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

/// What a code lets its holder do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grant {
    /// The setup code of a hub with no devices: its first device comes in at once, an owner, as the first person.
    Setup,
    /// An owner device's invite: that device (or another owner) says yes.
    Asked(String),
    /// A code e-mailed to a person: their new device comes in at once, as theirs.
    Person(String),
}

#[derive(Clone, Debug)]
pub struct Invite {
    pub code: String,
    pub grant: Grant,
    pub role: String,
    /// `None`: until it is used.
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
    /// The devices that answer it: those of this mesh.
    pub mesh: crate::hub::Mesh,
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

/// At most `limit` times for one key within `seconds`: e-mailed codes per address and per network address.
pub struct Window {
    seen: HashMap<String, Vec<Instant>>,
    limit: usize,
    seconds: u64,
}

impl Window {
    pub fn new(limit: usize, seconds: u64) -> Window {
        Window {
            seen: HashMap::new(),
            limit,
            seconds,
        }
    }

    /// Counts one more for `key`: `false` (and not counted) if it already had its `limit`.
    pub fn take(&mut self, key: &str) -> bool {
        let window = Duration::from_secs(self.seconds);
        let now = Instant::now();
        if self.seen.len() > 10_000 {
            self.seen
                .retain(|_, times| times.iter().any(|at| now.duration_since(*at) < window));
        }
        let times = self.seen.entry(key.to_string()).or_default();
        times.retain(|at| now.duration_since(*at) < window);
        if times.len() >= self.limit {
            return false;
        }
        times.push(now);
        true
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

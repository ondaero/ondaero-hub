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

/// The scan id locates a request. Only the initiating PC holds the separate finish secret.
#[derive(Clone)]
pub struct PcLogin {
    pub secret_hash: String,
    pub name: String,
    pub version: String,
    pub check: String,
    pub until: Instant,
    pub approved_by: Option<(String, String)>,
    pub denied: bool,
}

/// What a device signing in says of itself, and the role it comes in with.
pub struct Coming {
    pub name: String,
    pub kind: String,
    pub role: String,
    pub platform: String,
    pub app_version: String,
    /// What tells this installation from others (`Db::device_again`), "" if nothing.
    pub install: String,
}

pub struct Join {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub platform: String,
    pub app_version: String,
    /// What it says of its installation (`Db::device_again`), "" if nothing.
    pub install: String,
    pub check: String,
    pub by: Option<String>,
    pub role: String,
    pub until: Instant,
    pub status: Status,
    pub token: Option<String>,
    pub device: Option<Device>,
    /// The devices that answer it: those of this mesh.
    pub mesh: crate::hub::Mesh,
    /// It is being let in at this moment (`Hub::admit`).
    pub admitting: bool,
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

    /// In how many seconds `take` works for `key` again: 0 if it does now. Counts nothing.
    pub fn wait(&self, key: &str) -> u64 {
        let window = Duration::from_secs(self.seconds);
        let now = Instant::now();
        let mut left: Vec<Duration> = self
            .seen
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|at| window.checked_sub(now.duration_since(*at)))
            .filter(|left| !left.is_zero())
            .collect();
        if left.len() < self.limit {
            return 0;
        }
        left.sort_unstable();
        // One place is free once all but `limit - 1` of them are over; whole seconds, never too early.
        left[left.len() - self.limit].as_secs() + 1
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

impl Window {
    /// Whether `key` already had its `limit` (nothing counted).
    pub fn full(&mut self, key: &str) -> bool {
        let window = Duration::from_secs(self.seconds);
        let now = Instant::now();
        self.seen.get_mut(key).is_some_and(|times| {
            times.retain(|at| now.duration_since(*at) < window);
            times.len() >= self.limit
        })
    }
}

// A cloud hub's e-mailed codes: six digits, ten minutes, five tries each, proven against the hub's address.

/// How long the mailbox an account's e-mail was changed from may take the account back.
pub const EMAIL_UNDO_MS: i64 = 7 * 24 * 3600 * 1000;

/// Digits in a code mailed by a cloud hub.
pub const DIGITS: usize = 6;
pub const DIGITS_SECONDS: u64 = 10 * 60;
/// Wrong proofs of one code before it is void.
pub const DIGITS_TRIES: u32 = 5;
/// Codes mailed to one address in a day (besides `EMAIL_CODES_PER_ADDRESS` in an hour).
pub const CODES_PER_ADDRESS_DAY: usize = 10;
/// Wrong proofs from one client in ten minutes before it waits.
pub const WRONG_PER_CLIENT: usize = 20;
pub const WRONG_SECONDS: u64 = 10 * 60;
/// New accounts from one client in a day.
pub const ACCOUNTS_PER_CLIENT: usize = 5;
/// Code mails the whole hub sends in an hour (the mail relay's reputation).
pub const MAILS_PER_HOUR: usize = 1000;
/// How long a new device of an account waits for a yes from one of its devices before a second code lets it in.
pub const RECOVERY_MS: i64 = 24 * 3600 * 1000;
const DAY_SECONDS: u64 = 24 * 3600;
/// Wrong tries of the reviewers' lasting code in an hour, from everywhere together: it is never void, so this is what
/// keeps it from being guessed.
pub const REVIEW_WRONG_PER_HOUR: usize = 30;

/// `DIGITS` random digits.
pub fn digits() -> String {
    format!(
        "{:0width$}",
        crate::random::below(10u32.pow(DIGITS as u32)),
        width = DIGITS
    )
}

/// What a mailed code lets its holder do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Sign in to the account of the address (or make it).
    SignIn,
    /// Change the person's e-mail to this (verified) address.
    Email(String),
    /// Delete the person's account.
    Delete,
}

pub struct Mailed {
    code: String,
    pub purpose: Purpose,
    until: Instant,
    tries: u32,
}

/// The codes a cloud hub mailed (in memory: a restart loses them, and people ask again) and its limits.
pub struct MailedCodes {
    /// By what they are for: an address (signing in), or `<purpose>:<person>`.
    codes: HashMap<String, Mailed>,
    pub per_address_day: Window,
    pub wrong: Window,
    pub review_wrong: Window,
    pub accounts: Window,
    pub mails: Window,
    /// When "too many code mails" was last logged (once an hour).
    pub cap_logged: Option<Instant>,
}

impl Default for MailedCodes {
    fn default() -> MailedCodes {
        MailedCodes {
            codes: HashMap::new(),
            per_address_day: Window::new(CODES_PER_ADDRESS_DAY, DAY_SECONDS),
            wrong: Window::new(WRONG_PER_CLIENT, WRONG_SECONDS),
            review_wrong: Window::new(REVIEW_WRONG_PER_HOUR, 3600),
            accounts: Window::new(ACCOUNTS_PER_CLIENT, DAY_SECONDS),
            mails: Window::new(MAILS_PER_HOUR, EMAIL_CODES_SECONDS),
            cap_logged: None,
        }
    }
}

impl MailedCodes {
    /// A new code under `key`, in place of any before it.
    pub fn issue(&mut self, key: &str, purpose: Purpose) -> String {
        let now = Instant::now();
        if self.codes.len() > 10_000 {
            self.codes.retain(|_, mailed| mailed.until > now);
        }
        let code = digits();
        self.codes.insert(
            key.to_string(),
            Mailed {
                code: code.clone(),
                purpose,
                until: now + Duration::from_secs(DIGITS_SECONDS),
                tries: DIGITS_TRIES,
            },
        );
        code
    }

    pub fn forget(&mut self, key: &str) {
        self.codes.remove(key);
    }

    /// Uses up the code under `key` if `given` is its proof for `binding`: what it was for. A wrong proof uses one of
    /// the code's tries (the last one voids it); `None` for it, as for no code or one run out.
    pub fn prove(&mut self, key: &str, given: &str, binding: &str) -> Option<Purpose> {
        let mailed = self.codes.get_mut(key)?;
        if mailed.until <= Instant::now() {
            self.codes.remove(key);
            return None;
        }
        if same(&proof(&mailed.code, binding), given) {
            return self.codes.remove(key).map(|mailed| mailed.purpose);
        }
        mailed.tries = mailed.tries.saturating_sub(1);
        if mailed.tries == 0 {
            self.codes.remove(key);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_says_how_long_until_the_next_place() {
        let mut window = Window::new(2, 100);
        assert_eq!(window.wait("a"), 0);
        assert!(window.take("a"));
        assert_eq!(window.wait("a"), 0);
        assert!(window.take("a"));
        assert!((95..=100).contains(&window.wait("a")));
        assert!(!window.take("a"));
        assert_eq!(window.wait("b"), 0);
    }

    #[test]
    fn a_mailed_code_is_six_digits_once_and_five_tries() {
        for _ in 0..50 {
            let code = digits();
            assert_eq!(code.len(), 6);
            assert!(code.bytes().all(|b| b.is_ascii_digit()));
        }
        let mut codes = MailedCodes::default();
        let code = codes.issue("a@example.test", Purpose::SignIn);
        let right = proof(&code, "https://hub.example.test");
        // Bound to the hub's address: a proof made for another is wrong.
        assert_eq!(
            codes.prove(
                "a@example.test",
                &proof(&code, "https://evil.example.test"),
                "https://hub.example.test"
            ),
            None
        );
        assert_eq!(
            codes.prove("a@example.test", &right, "https://hub.example.test"),
            Some(Purpose::SignIn)
        );
        assert_eq!(codes.prove("a@example.test", &right, "https://hub.example.test"), None);

        let code = codes.issue("a@example.test", Purpose::SignIn);
        for _ in 0..DIGITS_TRIES {
            assert_eq!(codes.prove("a@example.test", "wrong", "x"), None);
        }
        assert_eq!(codes.prove("a@example.test", &proof(&code, "x"), "x"), None);

        // A new code replaces the one before.
        let first = codes.issue("b@example.test", Purpose::SignIn);
        let second = codes.issue("b@example.test", Purpose::SignIn);
        if first != second {
            assert_eq!(codes.prove("b@example.test", &proof(&first, "x"), "x"), None);
        }
        assert_eq!(
            codes.prove("b@example.test", &proof(&second, "x"), "x"),
            Some(Purpose::SignIn)
        );
    }
}

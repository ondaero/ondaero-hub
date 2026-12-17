// SPDX-License-Identifier: GPL-3.0-or-later
//! Secrets and ids from the system's random source (Python's `secrets`).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};

pub fn bytes(count: usize) -> Vec<u8> {
    let mut out = vec![0u8; count];
    SystemRandom::new().fill(&mut out).expect("the system's random source");
    out
}

/// `secrets.token_urlsafe(count)`.
pub fn token_urlsafe(count: usize) -> String {
    URL_SAFE_NO_PAD.encode(bytes(count))
}

/// `secrets.token_hex(count)`.
pub fn token_hex(count: usize) -> String {
    hex::encode(bytes(count))
}

/// An id for a row: 16 hex digits (users, spaces, lists, tokens).
pub fn id() -> String {
    token_hex(8)
}

/// `secrets.randbelow(bound)`: uniform, without the bias of a plain remainder.
pub fn below(bound: u32) -> u32 {
    assert!(bound > 0);
    let zone = u32::MAX - u32::MAX % bound;
    loop {
        let raw = u32::from_le_bytes(bytes(4).try_into().expect("4 bytes"));
        if raw < zone {
            return raw % bound;
        }
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! Found on the local network: a device broadcasts `ONDAERO?` to UDP port 47802; the hub answers who it is.
//!
//! Finding a hub is not trusting it: the answer's fingerprint is checked again when the device joins
//! (`joining::proof`), and nothing is shared before a device already in says yes.

use std::sync::Arc;

use serde_json::Value;
use tokio::net::UdpSocket;

use crate::hub::Hub;
use crate::py;

pub const ASK: &[u8] = b"ONDAERO?";

/// The answer to a datagram: the announcement as JSON text, if it asked.
pub fn answer(data: &[u8], announcement: &Value) -> Option<Vec<u8>> {
    (data.trim_ascii() == ASK).then(|| py::dumps(announcement, true).into_bytes())
}

pub async fn run(socket: UdpSocket, hub: Arc<Hub>) {
    let _ = socket.set_broadcast(true);
    let mut buffer = [0u8; 512];
    loop {
        let Ok((size, from)) = socket.recv_from(&mut buffer).await else {
            continue;
        };
        let announcement = hub.announcement(&hub.lock());
        if let Some(reply) = answer(&buffer[..size], &announcement) {
            let _ = socket.send_to(&reply, from).await;
        }
    }
}

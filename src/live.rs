// SPDX-License-Identifier: GPL-3.0-or-later
//! What the hub keeps in memory of those connected: the devices by person, each socket's queue, and whose turn it is
//! to change an object.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::Utf8Bytes;
use indexmap::IndexMap;
use tokio::sync::{Notify, OwnedMutexGuard, mpsc};

use crate::metrics::metrics;
use crate::store::Device;

// Devices

/// Every device, and each person's: what is sent to a person looks at their devices only.
#[derive(Default)]
pub struct Devices {
    all: IndexMap<String, Device>,
    by_user: HashMap<String, Vec<String>>,
}

impl Devices {
    pub fn get(&self, id: &str) -> Option<&Device> {
        self.all.get(id)
    }

    /// To change anything but whose it is.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Device> {
        self.all.get_mut(id)
    }

    pub fn contains_key(&self, id: &str) -> bool {
        self.all.contains_key(id)
    }

    pub fn values(&self) -> impl Iterator<Item = &Device> {
        self.all.values()
    }

    /// A person's devices, the oldest first.
    pub fn of(&self, user: &str) -> impl Iterator<Item = &Device> {
        let ids = self.by_user.get(user).map(Vec::as_slice).unwrap_or_default();
        ids.iter().filter_map(|id| self.all.get(id))
    }

    pub fn count(&self, user: &str) -> usize {
        self.by_user.get(user).map_or(0, Vec::len)
    }

    pub fn len(&self) -> usize {
        self.all.len()
    }

    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub fn insert(&mut self, device: Device) {
        self.remove(&device.id);
        self.by_user
            .entry(device.user_id.clone())
            .or_default()
            .push(device.id.clone());
        self.all.insert(device.id.clone(), device);
    }

    /// Gives a device to another person.
    pub fn give(&mut self, id: &str, user: &str) {
        if let Some(mut device) = self.all.get(id).cloned() {
            self.remove(id);
            device.user_id = user.into();
            self.insert(device);
        }
    }

    pub fn remove(&mut self, id: &str) -> Option<Device> {
        // Only a small hub lists all of its devices, so only there does their order count.
        let gone = if self.all.len() < 1000 {
            self.all.shift_remove(id)
        } else {
            self.all.swap_remove(id)
        }?;
        if let Some(ids) = self.by_user.get_mut(&gone.user_id) {
            ids.retain(|kept| kept != id);
            if ids.is_empty() {
                self.by_user.remove(&gone.user_id);
            }
        }
        Some(gone)
    }
}

// A socket's queue

/// What a socket's writer is told to do. A text is shared between the sockets it goes to, not copied.
#[derive(Clone, Debug)]
pub enum Outgoing {
    Text(Utf8Bytes),
    Close(u16, &'static str),
}

/// What may wait for one socket. A device that reads slower than this fills is let go; it connects again and gets
/// everything as it is then, so nothing is lost. A big space given to someone is many messages at once, so there is
/// room for that.
const QUEUE_MESSAGES: usize = 20_000;
const QUEUE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct Waiting {
    messages: AtomicUsize,
    bytes: AtomicUsize,
    over: AtomicBool,
    overflow: Notify,
}

/// A message in a socket's queue, counted while it waits.
pub struct Queued {
    pub out: Outgoing,
    at: Instant,
    bytes: usize,
    waiting: Arc<Waiting>,
}

impl Queued {
    /// How long it has waited.
    pub fn age(&self) -> Duration {
        self.at.elapsed()
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        self.waiting.messages.fetch_sub(1, Relaxed);
        self.waiting.bytes.fetch_sub(self.bytes, Relaxed);
        metrics().queued.fetch_sub(1, Relaxed);
        metrics().queued_bytes.fetch_sub(self.bytes as i64, Relaxed);
    }
}

/// The hub's end of a socket's queue: never waits.
#[derive(Clone)]
pub struct Peer {
    queue: mpsc::UnboundedSender<Queued>,
    waiting: Arc<Waiting>,
}

pub struct Inbox {
    queue: mpsc::UnboundedReceiver<Queued>,
    waiting: Arc<Waiting>,
}

pub fn peer() -> (Peer, Inbox) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let waiting = Arc::new(Waiting::default());
    (
        Peer {
            queue: sender,
            waiting: Arc::clone(&waiting),
        },
        Inbox {
            queue: receiver,
            waiting,
        },
    )
}

impl Peer {
    /// Whether it was queued: not for a socket that is gone or was let go.
    pub fn send(&self, out: Outgoing) -> bool {
        let bytes = match &out {
            Outgoing::Text(text) => text.len(),
            Outgoing::Close(..) => 0,
        };
        if self.waiting.over.load(Relaxed) {
            return false;
        }
        let messages = self.waiting.messages.fetch_add(1, Relaxed);
        let held = self.waiting.bytes.fetch_add(bytes, Relaxed);
        metrics().queued.fetch_add(1, Relaxed);
        metrics().queued_bytes.fetch_add(bytes as i64, Relaxed);
        let queued = Queued {
            out,
            at: Instant::now(),
            bytes,
            waiting: Arc::clone(&self.waiting),
        };
        // One message alone always fits (the welcome of someone with very many tasks).
        if messages > 0 && bytes > 0 && (messages >= QUEUE_MESSAGES || held + bytes > QUEUE_BYTES) {
            if !self.waiting.over.swap(true, Relaxed) {
                metrics().slow_closed.fetch_add(1, Relaxed);
                self.waiting.overflow.notify_one();
            }
            return false;
        }
        metrics().sent.fetch_add(1, Relaxed);
        self.queue.send(queued).is_ok()
    }
}

impl Inbox {
    pub async fn next(&mut self) -> Option<Queued> {
        self.queue.recv().await
    }

    /// A handle that waits for the queue to overflow.
    pub fn overflow(&self) -> impl Future<Output = ()> + Send + use<> {
        let waiting = Arc::clone(&self.waiting);
        async move { waiting.overflow.notified().await }
    }
}

// Turns

/// One at a time for each key: for changes that read, decide, write and tell. A turn is asked for with the database
/// connection already in hand, and nothing else is waited for while it is held but that connection's own queries.
#[derive(Default)]
pub struct Turns(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

pub type Turn = OwnedMutexGuard<()>;

impl Turns {
    fn of(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut turns = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if turns.len() >= 1024 && turns.len().is_power_of_two() {
            // Nobody holds or waits for those only the map knows.
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        }
        Arc::clone(turns.entry(key.to_string()).or_default())
    }

    pub async fn take(&self, key: &str) -> Turn {
        self.of(key).lock_owned().await
    }

    /// The turn, if nobody has it.
    pub fn try_take(&self, key: &str) -> Option<Turn> {
        self.of(key).try_lock_owned().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, user: &str) -> Device {
        Device {
            id: id.into(),
            name: id.into(),
            kind: "phone".into(),
            battery: None,
            charging: false,
            last_seen_ms: 0,
            role: "owner".into(),
            platform: String::new(),
            app_version: String::new(),
            user_id: user.into(),
            accepts: None,
        }
    }

    #[test]
    fn a_persons_devices_are_theirs_alone() {
        let mut devices = Devices::default();
        for (id, user) in [("a1", "a"), ("b1", "b"), ("a2", "a")] {
            devices.insert(device(id, user));
        }
        let of = |devices: &Devices, user: &str| devices.of(user).map(|kept| kept.id.clone()).collect::<Vec<_>>();
        assert_eq!(of(&devices, "a"), ["a1", "a2"]);
        // Given to someone else.
        devices.insert(device("a1", "b"));
        assert_eq!(of(&devices, "a"), ["a2"]);
        assert_eq!(of(&devices, "b"), ["b1", "a1"]);
        assert!(devices.remove("a2").is_some());
        assert_eq!((devices.count("a"), devices.len()), (0, 2));
    }

    #[tokio::test]
    async fn a_socket_that_does_not_read_is_let_go() {
        let (peer, mut inbox) = peer();
        let big = || Outgoing::Text("x".repeat(QUEUE_BYTES / 4).into());
        assert!((0..4).all(|_| peer.send(big())));
        let overflow = inbox.overflow();
        assert!(!peer.send(big()));
        overflow.await;
        // Nothing more is kept for it.
        assert!(!peer.send(Outgoing::Text("small".into())));
        for _ in 0..4 {
            inbox.next().await.unwrap();
        }
        assert_eq!(peer.waiting.messages.load(Relaxed), 0);
        assert_eq!(peer.waiting.bytes.load(Relaxed), 0);
    }

    #[tokio::test]
    async fn one_message_fits_however_big() {
        let (peer, _inbox) = peer();
        assert!(peer.send(Outgoing::Text("x".repeat(QUEUE_BYTES * 2).into())));
    }
}

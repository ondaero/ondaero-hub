// SPDX-License-Identifier: GPL-3.0-or-later
//! Cloud mode (`ONDAERO_HUB_MODE=cloud`): one public hub where every account sees only its own devices and the
//! spaces it shares.

mod common;

use std::path::{Path, PathBuf};

use ondaero_hub::config::Mode;
use ondaero_hub::store::Store;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

// 1: the mode guard

#[test]
fn a_database_keeps_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sync.db");
    let store = Store::open(&path).unwrap();
    store.claim_mode(Mode::Cloud, false).unwrap();
    store.claim_mode(Mode::Cloud, false).unwrap();
    assert!(store.claim_mode(Mode::SelfHost, false).is_err());
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.get("hub_mode").unwrap(), "cloud");
    assert!(store.claim_mode(Mode::SelfHost, false).is_err());
    store.claim_mode(Mode::SelfHost, true).unwrap();
    assert_eq!(store.get("hub_mode").unwrap(), "selfhost");
    assert!(store.claim_mode(Mode::Cloud, false).is_err());
}

#[test]
fn a_database_from_before_modes_is_a_self_hosted_one() {
    for fixture in ["sync.db", "sync-old.db"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sync.db");
        std::fs::copy(fixtures().join(fixture), &path).unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.count_devices().unwrap() > 0, "{fixture}");
        // A family's database never quietly becomes a cloud hub's.
        assert!(store.claim_mode(Mode::Cloud, false).is_err(), "{fixture}");
        assert!(store.get("hub_mode").unwrap().is_null());
        store.claim_mode(Mode::SelfHost, false).unwrap();
        assert_eq!(store.get("hub_mode").unwrap(), "selfhost");
    }
}

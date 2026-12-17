// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's settings, from the environment: `ONDAERO_HUB_<NAME>` (or `ISLE_HUB_<NAME>`, the name before Ondaero).

use std::net::IpAddr;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    pub db: PathBuf,
    pub data_dir: PathBuf,
    pub name: String,
    pub tls_port: u16,
    /// The plain port of protocol 1, open only while the setup token is there.
    pub plain_port: Option<u16>,
    pub discovery_port: Option<u16>,
    /// One address to listen on; every address if not given.
    pub bind: Option<IpAddr>,
    pub setup_token: Option<String>,
    pub phone_url: Option<String>,
}

/// `ONDAERO_HUB_<name>` from the environment; `ISLE_HUB_<name>` still works.
pub fn setting(name: &str, default: &str) -> String {
    [format!("ONDAERO_HUB_{name}"), format!("ISLE_HUB_{name}")]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// A file's text without the spaces around it; empty if it cannot be read.
pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

fn port(name: &str, default: &str) -> Result<u16, String> {
    let value = setting(name, default);
    value
        .trim()
        .parse()
        .map_err(|_| format!("ONDAERO_HUB_{name} is not a port: {value}"))
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let db = PathBuf::from(setting("DB", "/var/lib/ondaero-hub/sync.db"));
        let beside = db
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let data_dir = PathBuf::from(setting("DATA", &beside.to_string_lossy()));
        // The old shared token: kept only while devices still use it; the plain port stays open beside it.
        let token = read(Path::new(&setting("TOKEN_FILE", "/etc/ondaero-hub/token")));
        let setup_token = (!token.is_empty()).then_some(token);
        if setup_token.as_ref().is_some_and(|token| token.chars().count() < 16) {
            return Err("the setup token is too short".into());
        }
        let plain = setting("PLAIN", if setup_token.is_some() { "1" } else { "0" }) == "1";
        let phone_url = read(Path::new(&setting("PHONE_FILE", "/etc/ondaero-hub/phone-url")));
        let bind = setting("BIND", "");
        Ok(Config {
            db,
            data_dir,
            name: setting("NAME", "Ondaero Hub"),
            tls_port: port("TLS_PORT", "47801")?,
            plain_port: if plain { Some(port("PORT", "47800")?) } else { None },
            discovery_port: Some(port("DISCOVERY_PORT", "47802")?).filter(|port| *port != 0),
            bind: if bind.is_empty() {
                None
            } else {
                Some(
                    bind.parse()
                        .map_err(|_| format!("ONDAERO_HUB_BIND is not an address: {bind}"))?,
                )
            },
            setup_token,
            phone_url: (!phone_url.is_empty()).then_some(phone_url),
        })
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's settings, from the environment: `ONDAERO_HUB_<NAME>` (or `ISLE_HUB_<NAME>`, the name before Ondaero).

use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// How the hub is run: a person's or a family's own hub (the default), or the one public hub where anyone signs
/// up with an e-mail code and every account sees only its own devices (`ONDAERO_HUB_MODE=cloud`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    SelfHost,
    Cloud,
}

impl Mode {
    /// As kept in the database (kv `hub_mode`) and written in `ONDAERO_HUB_MODE`.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::SelfHost => "selfhost",
            Mode::Cloud => "cloud",
        }
    }
}

/// What one account of a cloud hub may keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of attachments and sent files together.
    pub storage: u64,
    /// Bytes in one file (an attachment or a sent file).
    pub file: u64,
    pub devices: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            storage: 1024 * 1024 * 1024,
            file: 25 * 1024 * 1024,
            devices: 10,
        }
    }
}

/// What only a cloud hub has.
#[derive(Clone, Debug)]
pub struct Cloud {
    /// `https://host[:port]`, as the apps reach the hub: e-mailed codes are proven against it.
    pub public_url: String,
    /// The website's address (`ONDAERO_HUB_APP_URL`; the hub's own if not given): links in e-mails open there.
    pub app_url: String,
    /// Whether an e-mail with no account yet may make one (`ONDAERO_HUB_SIGNUP=open`); closed by default.
    pub signup_open: bool,
    /// A verified, single-use sign-in code suffices even for an account with existing devices.
    pub email_code_only: bool,
    pub limits: Limits,
    /// Proxies whose `X-Forwarded-For` is believed (`ONDAERO_HUB_TRUSTED_PROXIES`, CIDRs).
    pub trusted_proxies: Vec<crate::net::Cidr>,
    /// The operator's listener on 127.0.0.1 (`ONDAERO_HUB_ADMIN_PORT`, 0: off) and its bearer token
    /// (`ONDAERO_HUB_ADMIN_TOKEN`; without one the listener is off).
    pub admin_port: Option<u16>,
    pub admin_token: Option<String>,
}

impl Cloud {
    /// A cloud hub at `public_url` with the default limits, sign-up open: for tests.
    pub fn new(public_url: &str) -> Cloud {
        let public_url = normal_url(public_url).unwrap_or_else(|_| public_url.trim_end_matches('/').to_string());
        Cloud {
            app_url: public_url.clone(),
            public_url,
            signup_open: true,
            email_code_only: false,
            limits: Limits::default(),
            trusted_proxies: Vec::new(),
            admin_port: None,
            admin_token: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    /// Start even if the database was last run in the other mode (`ondaero-hub --force-mode`).
    pub force_mode: bool,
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
    /// The time zone of due times and "today" (IANA); the system's if empty.
    pub time_zone: String,
    /// The API and MCP listener: off when its port is 0. Only this computer reaches it unless `api_bind` says
    /// otherwise; a reverse proxy in front gives it to the internet (README).
    pub api_port: Option<u16>,
    pub api_bind: IpAddr,
    /// The address clients reach the API at, as they see it (behind a proxy: its https address).
    pub public_url: String,
    /// Web pages allowed to call MCP from a browser (`Origin`); none by default.
    pub api_origins: Vec<String>,
    /// Cloud mode: the one plain HTTP port behind the platform's proxy (`ONDAERO_HUB_HTTP_PORT`, 8080).
    pub http_port: u16,
    /// Cloud mode only.
    pub cloud: Option<Cloud>,
}

/// `ONDAERO_HUB_<name>` from the environment; `ISLE_HUB_<name>` still works.
pub fn setting(name: &str, default: &str) -> String {
    setting_in(&|key| std::env::var(key).ok(), name, default)
}

type Source<'a> = &'a dyn Fn(&str) -> Option<String>;

fn setting_in(source: Source, name: &str, default: &str) -> String {
    [format!("ONDAERO_HUB_{name}"), format!("ISLE_HUB_{name}")]
        .iter()
        .filter_map(|key| source(key))
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

/// A file's text without the spaces around it; empty if it cannot be read.
pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .unwrap_or_default()
}

fn port(source: Source, name: &str, default: &str) -> Result<u16, String> {
    let value = setting_in(source, name, default);
    value
        .trim()
        .parse()
        .map_err(|_| format!("ONDAERO_HUB_{name} is not a port: {value}"))
}

fn count(source: Source, name: &str, default: u64) -> Result<u64, String> {
    let value = setting_in(source, name, &default.to_string());
    value
        .trim()
        .parse()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("ONDAERO_HUB_{name} is not a positive number: {value}"))
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        Config::from_source(&|key| std::env::var(key).ok())
    }

    /// The settings from `source` (the environment's variables, or a test's).
    pub fn from_source(source: Source) -> Result<Config, String> {
        let setting = |name: &str, default: &str| setting_in(source, name, default);
        let mode = match setting("MODE", "selfhost").as_str() {
            "selfhost" | "self-host" => Mode::SelfHost,
            "cloud" => Mode::Cloud,
            other => return Err(format!("ONDAERO_HUB_MODE is selfhost or cloud, not {other}")),
        };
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
        let api_port = port(source, "API_PORT", "47803")?;
        let api_bind = setting("API_BIND", "127.0.0.1");
        let api_bind: IpAddr = api_bind
            .parse()
            .map_err(|_| format!("ONDAERO_HUB_API_BIND is not an address: {api_bind}"))?;
        let shown_host = if api_bind.is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            api_bind.to_string()
        };
        let shown_host = if shown_host.contains(':') {
            format!("[{shown_host}]")
        } else {
            shown_host
        };
        let mut public_url = setting("PUBLIC_URL", &format!("http://{shown_host}:{api_port}"))
            .trim_end_matches('/')
            .to_string();
        // A cloud hub takes the scheme in any case (it is made lower case below).
        let scheme = if mode == Mode::Cloud {
            public_url.trim().to_ascii_lowercase()
        } else {
            public_url.clone()
        };
        if !(scheme.starts_with("https://") || scheme.starts_with("http://")) {
            return Err(format!(
                "ONDAERO_HUB_PUBLIC_URL is not an http(s) address: {public_url}"
            ));
        }
        let cloud = match mode {
            Mode::SelfHost => None,
            Mode::Cloud => {
                // What a cloud hub must have, and what it must not: the old shared token and its plain port would
                // let anyone in as the first person.
                // One spelling of the address, for `/v1/info` and for the codes' proofs alike.
                public_url = normal_url(&public_url)?;
                if setup_token.is_some() {
                    return Err("cloud mode does not start with a setup token file (ONDAERO_HUB_TOKEN_FILE)".into());
                }
                if plain {
                    return Err("cloud mode has no plain protocol-1 port (ONDAERO_HUB_PLAIN)".into());
                }
                if setting("SMTP_HOST", "").is_empty() {
                    return Err("cloud mode needs mail: ONDAERO_HUB_SMTP_HOST and the rest (README)".into());
                }
                let signup_open = match setting("SIGNUP", "closed").as_str() {
                    "closed" => false,
                    "open" => true,
                    other => return Err(format!("ONDAERO_HUB_SIGNUP is open or closed, not {other}")),
                };
                let email_code_only = match setting("EMAIL_SIGNIN", "confirm_device").as_str() {
                    "confirm_device" => false,
                    "code_only" => true,
                    other => {
                        return Err(format!(
                            "ONDAERO_HUB_EMAIL_SIGNIN is confirm_device or code_only, not {other}"
                        ));
                    }
                };
                let trusted = setting("TRUSTED_PROXIES", "");
                let trusted_proxies = trusted
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(|part| {
                        crate::net::Cidr::parse(part)
                            .ok_or_else(|| format!("ONDAERO_HUB_TRUSTED_PROXIES: not an address range: {part}"))
                    })
                    .collect::<Result<_, _>>()?;
                let admin_token = setting("ADMIN_TOKEN", "");
                if !admin_token.is_empty() && admin_token.chars().count() < 24 {
                    return Err("ONDAERO_HUB_ADMIN_TOKEN is too short (24 characters at least)".into());
                }
                let app_url = match setting("APP_URL", "").as_str() {
                    "" => public_url.clone(),
                    given => {
                        normal_url(given).map_err(|_| format!("ONDAERO_HUB_APP_URL is not an address: {given}"))?
                    }
                };
                Some(Cloud {
                    public_url: public_url.clone(),
                    app_url,
                    signup_open,
                    email_code_only,
                    limits: Limits {
                        storage: count(source, "ACCOUNT_STORAGE", Limits::default().storage)?,
                        file: count(source, "FILE_MAX", Limits::default().file)?,
                        devices: count(source, "ACCOUNT_DEVICES", Limits::default().devices as u64)? as usize,
                    },
                    trusted_proxies,
                    admin_port: Some(port(source, "ADMIN_PORT", "47809")?).filter(|port| *port != 0),
                    admin_token: (!admin_token.is_empty()).then_some(admin_token),
                })
            }
        };
        Ok(Config {
            mode,
            force_mode: false,
            db,
            data_dir,
            name: setting("NAME", "Ondaero Hub"),
            tls_port: port(source, "TLS_PORT", "47801")?,
            plain_port: if plain {
                Some(port(source, "PORT", "47800")?)
            } else {
                None
            },
            discovery_port: Some(port(source, "DISCOVERY_PORT", "47802")?)
                .filter(|port| *port != 0 && mode == Mode::SelfHost),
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
            time_zone: setting("TZ", if mode == Mode::Cloud { "UTC" } else { "" }),
            api_port: Some(api_port).filter(|port| *port != 0),
            api_bind,
            public_url,
            api_origins: setting("API_ORIGINS", "")
                .split(',')
                .map(|origin| origin.trim().trim_end_matches('/').to_string())
                .filter(|origin| !origin.is_empty())
                .collect(),
            http_port: port(source, "HTTP_PORT", "8080")?,
            cloud,
        })
    }
}

/// A cloud hub's public address in one spelling: `https://` and the host in lower case, its default port (443) left out,
/// nothing after the host but an optional `/`. `https://Hub.Example.com:443/` is `https://hub.example.com`.
pub fn normal_url(given: &str) -> Result<String, String> {
    let wrong = || format!("cloud mode needs ONDAERO_HUB_PUBLIC_URL, an https:// address with no path: {given}");
    let url = url::Url::parse(given.trim()).map_err(|_| wrong())?;
    if url.scheme() != "https"
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(wrong());
    }
    let host = url.host_str().filter(|host| !host.is_empty()).ok_or_else(wrong)?;
    Ok(match url.port() {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let mut vars: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (format!("ONDAERO_HUB_{key}"), value.to_string()))
            .collect();
        // Never the machine's own files.
        vars.entry("ONDAERO_HUB_TOKEN_FILE".into())
            .or_insert_with(|| "/nonexistent/token".into());
        vars.entry("ONDAERO_HUB_PHONE_FILE".into())
            .or_insert_with(|| "/nonexistent/phone".into());
        Config::from_source(&move |key| vars.get(key).cloned())
    }

    const CLOUD: [(&str, &str); 3] = [
        ("MODE", "cloud"),
        ("PUBLIC_URL", "https://hub.example.test"),
        ("SMTP_HOST", "smtp.example.test"),
    ];

    #[test]
    fn self_host_is_the_default() {
        let config = parse(&[]).unwrap();
        assert_eq!(config.mode, Mode::SelfHost);
        assert!(config.cloud.is_none());
        assert_eq!(config.discovery_port, Some(47802));
        assert_eq!(config.time_zone, "");
        assert!(parse(&[("MODE", "public")]).is_err());
    }

    #[test]
    fn a_cloud_address_has_one_spelling() {
        for given in [
            "https://hub.ondaero.com",
            "https://Hub.Ondaero.COM:443/",
            "HTTPS://hub.ondaero.com/",
            " https://hub.ondaero.com:443",
        ] {
            let mut pairs = CLOUD.to_vec();
            pairs[1] = ("PUBLIC_URL", given);
            let config = parse(&pairs).unwrap_or_else(|error| panic!("{given}: {error}"));
            assert_eq!(config.public_url, "https://hub.ondaero.com", "{given}");
            assert_eq!(config.cloud.unwrap().public_url, "https://hub.ondaero.com", "{given}");
        }
        assert_eq!(
            normal_url("https://hub.ondaero.com:8443/").unwrap(),
            "https://hub.ondaero.com:8443"
        );
        assert_eq!(normal_url("https://[FD00::1]:443").unwrap(), "https://[fd00::1]");
        for wrong in [
            "https://hub.ondaero.com/app",
            "https://hub.ondaero.com/?x=1",
            "https://hub.ondaero.com/#top",
            "https://user@hub.ondaero.com",
            "http://hub.ondaero.com",
            "https://",
        ] {
            let mut pairs = CLOUD.to_vec();
            pairs[1] = ("PUBLIC_URL", wrong);
            assert!(parse(&pairs).is_err(), "{wrong}");
        }
        // A self-hosted hub keeps its address as it was given (less a trailing slash).
        let config = parse(&[("PUBLIC_URL", "https://Hub.Example.test:443/")]).unwrap();
        assert_eq!(config.public_url, "https://Hub.Example.test:443");
    }

    #[test]
    fn cloud_mode_has_its_defaults_and_checks() {
        let config = parse(&CLOUD).unwrap();
        assert_eq!(config.mode, Mode::Cloud);
        let cloud = config.cloud.unwrap();
        assert!(!cloud.signup_open);
        assert!(!cloud.email_code_only);
        assert_eq!(cloud.limits, Limits::default());
        assert_eq!(cloud.limits.file, 25 * 1024 * 1024);
        assert_eq!(cloud.limits.devices, 10);
        assert_eq!(cloud.admin_port, Some(47809));
        assert_eq!(cloud.admin_token, None);
        assert_eq!(config.discovery_port, None);
        assert_eq!(config.http_port, 8080);
        assert_eq!(config.time_zone, "UTC");

        let mut open = CLOUD.to_vec();
        open.push(("EMAIL_SIGNIN", "code_only"));
        open.extend([("SIGNUP", "open"), ("ACCOUNT_DEVICES", "3"), ("FILE_MAX", "1000")]);
        let cloud = parse(&open).unwrap().cloud.unwrap();
        assert!(cloud.signup_open);
        assert!(cloud.email_code_only);
        assert_eq!((cloud.limits.devices, cloud.limits.file), (3, 1000));

        for (key, value) in [
            ("PUBLIC_URL", "http://hub.example.test"),
            ("SMTP_HOST", ""),
            ("PLAIN", "1"),
            ("SIGNUP", "maybe"),
            ("EMAIL_SIGNIN", "maybe"),
            ("ACCOUNT_STORAGE", "0"),
            ("TRUSTED_PROXIES", "not-a-range"),
            ("ADMIN_TOKEN", "short"),
        ] {
            let mut wrong: Vec<(&str, &str)> = CLOUD.iter().copied().filter(|(name, _)| *name != key).collect();
            wrong.push((key, value));
            assert!(parse(&wrong).is_err(), "{key}={value}");
        }
    }

    #[test]
    fn cloud_mode_refuses_a_setup_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "setup-token-0123456789").unwrap();
        let path = token.to_string_lossy().into_owned();
        let mut with_token = CLOUD.to_vec();
        with_token.push(("TOKEN_FILE", &path));
        assert!(parse(&with_token).is_err());
    }
}

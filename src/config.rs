// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's settings, from the environment: `ONDAERO_HUB_<NAME>` (or `ISLE_HUB_<NAME>`, the name before Ondaero).

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::db::PgSettings;
use crate::storage::S3Config;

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

/// The shortest part before `@` of the review address: it is half of the secret, so nobody may guess it.
const REVIEW_NAME_MIN: usize = 20;

/// The app stores' reviewers' way in (`ONDAERO_HUB_REVIEW_EMAIL`, `ONDAERO_HUB_REVIEW_CODE`): this one address signs
/// in with this one code, again and again, and nothing is ever mailed to it.
#[derive(Clone)]
pub struct Review {
    /// As `tasks::clean_email` gives it.
    pub email: String,
    pub code: String,
}

impl Review {
    /// Both or neither. The errors never repeat what was given.
    pub fn new(email: &str, code: &str) -> Result<Option<Review>, String> {
        if email.is_empty() && code.is_empty() {
            return Ok(None);
        }
        if email.is_empty() || code.is_empty() {
            return Err("ONDAERO_HUB_REVIEW_EMAIL and ONDAERO_HUB_REVIEW_CODE go together".into());
        }
        let email = crate::tasks::clean_email(email).ok_or("ONDAERO_HUB_REVIEW_EMAIL is not an e-mail address")?;
        if email.split('@').next().unwrap_or_default().len() < REVIEW_NAME_MIN {
            return Err(format!(
                "ONDAERO_HUB_REVIEW_EMAIL is too easy to guess ({REVIEW_NAME_MIN} characters before the @ at least)"
            ));
        }
        // What the apps take as an e-mailed code.
        if code.len() != crate::joining::DIGITS || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("ONDAERO_HUB_REVIEW_CODE is six digits".into());
        }
        Ok(Some(Review {
            email,
            code: code.to_string(),
        }))
    }
}

/// Never in a log.
impl std::fmt::Debug for Review {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Review(..)")
    }
}

/// What only a cloud hub has.
#[derive(Clone, Debug)]
pub struct Cloud {
    /// `https://host[:port]`, as the apps reach the hub: e-mailed codes are proven against it.
    pub public_url: String,
    /// The website's address (`ONDAERO_HUB_APP_URL`; the hub's own if not given): links in e-mails open there.
    pub app_url: String,
    /// The MCP server's address for outside clients (`ONDAERO_HUB_MCP_URL`; `/mcp` of the hub's own if not given): what
    /// their OAuth tokens are for.
    pub mcp_url: String,
    /// Optional public roadmap source, exactly one space id.
    pub roadmap: String,
    pub roadmap_auto: bool,
    pub ideas_space: String,
    pub ideas_list: String,
    pub ideas_development_list: String,
    /// Whether an e-mail with no account yet may make one (`ONDAERO_HUB_SIGNUP=open`); closed by default.
    pub signup_open: bool,
    /// A verified, single-use sign-in code suffices even for an account with existing devices.
    pub email_code_only: bool,
    /// Off (`None`) unless the operator sets it.
    pub review: Option<Review>,
    /// Accounts that may see how many people use the hub (`ONDAERO_HUB_OPERATORS`, person ids); nobody by default.
    pub operators: Vec<String>,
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
            roadmap: String::new(),
            roadmap_auto: false,
            ideas_space: String::new(),
            ideas_list: String::new(),
            ideas_development_list: String::new(),
            mcp_url: format!("{public_url}/mcp"),
            public_url,
            signup_open: true,
            email_code_only: false,
            review: None,
            operators: Vec::new(),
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
    /// PostgreSQL instead of the SQLite file `db` (`ONDAERO_HUB_DATABASE_BACKEND=postgres`).
    pub postgres: Option<Postgres>,
    /// The bucket files are kept in (`ONDAERO_HUB_FILES=s3`); none: the data folder.
    pub s3: Option<S3Config>,
    /// The most bytes of files on their way at once (`ONDAERO_HUB_FILES_TOTAL`).
    pub files_total: u64,
    /// `/metrics`, `/livez` and `/readyz` for the operator's monitoring (`ONDAERO_HUB_METRICS_PORT`; 0, off).
    pub metrics_port: Option<u16>,
    pub metrics_bind: IpAddr,
    pub calendars: Calendars,
}

/// Connected calendars (`calendar`).
#[derive(Clone, Debug)]
pub struct Calendars {
    /// The key accounts' passwords are kept under (`ONDAERO_HUB_SECRETS_KEY`); empty: one in the data folder.
    key: String,
    /// Calendar servers on the hub's own network, and plain http (`ONDAERO_HUB_CALENDAR_PRIVATE`).
    pub private: bool,
    /// The OAuth client for Google Calendar (`ONDAERO_HUB_GOOGLE_CLIENT_ID`, `_SECRET`); none: no Google sign-in.
    pub google: Option<crate::calendar::google::App>,
}

#[derive(Clone, Debug)]
pub struct Postgres {
    pub settings: PgSettings,
    /// The role that changes the schema, if not the hub's own (`ONDAERO_HUB_DATABASE_MIGRATE_URL`).
    pub migrate: Option<PgSettings>,
    /// Whether the hub brings the schema up to date as it starts (`ONDAERO_HUB_DATABASE_MIGRATE=start`, the default)
    /// or only `ondaero-hub migrate` does (`command`).
    pub migrate_at_start: bool,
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

/// A secret: `ONDAERO_HUB_<name>`, or the text of the file `ONDAERO_HUB_<name>_FILE` names (a mounted secret).
fn secret(source: Source, name: &str) -> Result<String, String> {
    let value = setting_in(source, name, "");
    let file = setting_in(source, &format!("{name}_FILE"), "");
    if !value.is_empty() || file.is_empty() {
        return Ok(value);
    }
    let text = read(Path::new(&file));
    if text.is_empty() {
        return Err(format!("ONDAERO_HUB_{name}_FILE: {file} cannot be read or is empty"));
    }
    Ok(text)
}

/// Where the database is. A cloud hub told to use PostgreSQL never falls back to a file: without its address, or with
/// one that does not answer, it does not start.
fn postgres(source: Source, mode: Mode) -> Result<Option<Postgres>, String> {
    let url = secret(source, "DATABASE_URL")?;
    match setting_in(source, "DATABASE_BACKEND", "").as_str() {
        "sqlite" if url.is_empty() => return Ok(None),
        "sqlite" => return Err("ONDAERO_HUB_DATABASE_BACKEND is sqlite, but ONDAERO_HUB_DATABASE_URL is given".into()),
        "postgres" if url.is_empty() => {
            return Err("ONDAERO_HUB_DATABASE_BACKEND=postgres needs ONDAERO_HUB_DATABASE_URL".into());
        }
        "postgres" => {}
        "" if url.is_empty() && mode == Mode::Cloud => {
            return Err(
                "a cloud hub needs ONDAERO_HUB_DATABASE_BACKEND: postgres (with ONDAERO_HUB_DATABASE_URL), \
                        or sqlite for a small one on a single file"
                    .into(),
            );
        }
        "" if url.is_empty() => return Ok(None),
        "" => {}
        other => {
            return Err(format!(
                "ONDAERO_HUB_DATABASE_BACKEND is postgres or sqlite, not {other}"
            ));
        }
    }
    let given = |url: &str| -> Result<PgSettings, String> {
        let mut settings = PgSettings::new(url);
        // What is wrong with it is said without it: it has the password.
        settings
            .options()
            .map_err(|_| "ONDAERO_HUB_DATABASE_URL is not a postgres:// address".to_string())?;
        settings.pool_min = count(source, "DB_POOL_MIN", 2)? as u32;
        settings.pool_max = count(source, "DB_POOL_MAX", 20)? as u32;
        settings.acquire = Duration::from_millis(count(source, "DB_ACQUIRE_TIMEOUT_MS", 5_000)?);
        settings.statement = Duration::from_millis(count(source, "DB_STATEMENT_TIMEOUT_MS", 15_000)?);
        if settings.pool_min > settings.pool_max {
            return Err("ONDAERO_HUB_DB_POOL_MIN is more than ONDAERO_HUB_DB_POOL_MAX".into());
        }
        // One connection is the lease's (`lease`), one at least for work beside the longest of it.
        if settings.pool_max < 2 {
            return Err("ONDAERO_HUB_DB_POOL_MAX is at least 2".into());
        }
        Ok(settings)
    };
    let migrate_url = secret(source, "DATABASE_MIGRATE_URL")?;
    Ok(Some(Postgres {
        settings: given(&url)?,
        migrate: if migrate_url.is_empty() {
            None
        } else {
            Some(given(&migrate_url)?)
        },
        migrate_at_start: match setting_in(source, "DATABASE_MIGRATE", "start").as_str() {
            "start" => true,
            "command" => false,
            other => return Err(format!("ONDAERO_HUB_DATABASE_MIGRATE is start or command, not {other}")),
        },
    }))
}

fn s3(source: Source) -> Result<Option<S3Config>, String> {
    match setting_in(source, "FILES", "local").as_str() {
        "local" => return Ok(None),
        "s3" => {}
        other => return Err(format!("ONDAERO_HUB_FILES is local or s3, not {other}")),
    }
    let needed = |name: &str, value: String| {
        if value.is_empty() {
            Err(format!("ONDAERO_HUB_FILES=s3 needs ONDAERO_HUB_{name}"))
        } else {
            Ok(value)
        }
    };
    let config = S3Config {
        endpoint: needed("S3_ENDPOINT", setting_in(source, "S3_ENDPOINT", ""))?,
        region: setting_in(source, "S3_REGION", "us-east-1"),
        bucket: needed("S3_BUCKET", setting_in(source, "S3_BUCKET", ""))?,
        prefix: setting_in(source, "S3_PREFIX", ""),
        access_key: needed("S3_ACCESS_KEY", secret(source, "S3_ACCESS_KEY")?)?,
        secret_key: needed("S3_SECRET_KEY", secret(source, "S3_SECRET_KEY")?)?,
    };
    crate::storage::Bucket::new(config.clone())?;
    Ok(Some(config))
}

fn calendars(source: Source, mode: Mode, cloud: Option<&Cloud>) -> Result<Calendars, String> {
    let client = setting_in(source, "GOOGLE_CLIENT_ID", "");
    let client_secret = secret(source, "GOOGLE_CLIENT_SECRET")?;
    // The web app's page, which hands the answer on with the person's own token.
    let page = cloud.map(|cloud| format!("{}/app/calendar/google", cloud.app_url));
    let redirect = setting_in(source, "GOOGLE_REDIRECT", &page.unwrap_or_default());
    let google = match (client.is_empty(), client_secret.is_empty()) {
        (true, true) => None,
        (false, false) if !redirect.is_empty() => {
            Some(crate::calendar::google::App::new(&client, &client_secret, &redirect))
        }
        (false, false) => return Err("Google Calendar needs ONDAERO_HUB_GOOGLE_REDIRECT, the app's page".into()),
        _ => return Err("ONDAERO_HUB_GOOGLE_CLIENT_ID and ONDAERO_HUB_GOOGLE_CLIENT_SECRET go together".into()),
    };
    let private = setting_in(source, "CALENDAR_PRIVATE", if mode == Mode::Cloud { "0" } else { "1" });
    Ok(Calendars {
        key: secret(source, "SECRETS_KEY")?,
        private: private == "1",
        google,
    })
}

impl Config {
    /// What the hub's calendars need; makes the key the first time.
    pub fn calendars(&self) -> Result<crate::calendar::Settings, String> {
        Ok(crate::calendar::Settings {
            safe: crate::calendar::Safe::of(&self.calendars.key, &self.data_dir)?,
            private: self.calendars.private,
            google: self.calendars.google.clone(),
        })
    }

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
                let admin_token = secret(source, "ADMIN_TOKEN")?;
                if !admin_token.is_empty() && admin_token.chars().count() < 24 {
                    return Err("ONDAERO_HUB_ADMIN_TOKEN is too short (24 characters at least)".into());
                }
                let app_url = match setting("APP_URL", "").as_str() {
                    "" => public_url.clone(),
                    given => {
                        normal_url(given).map_err(|_| format!("ONDAERO_HUB_APP_URL is not an address: {given}"))?
                    }
                };
                let mcp_url = match setting("MCP_URL", "").as_str() {
                    "" => format!("{public_url}/mcp"),
                    given => {
                        let host = given.trim().strip_suffix("/mcp").unwrap_or_default();
                        let host = normal_url(host).map_err(|_| {
                            format!("ONDAERO_HUB_MCP_URL is an address that ends with /mcp, not {given}")
                        })?;
                        format!("{host}/mcp")
                    }
                };
                Some(Cloud {
                    public_url: public_url.clone(),
                    app_url,
                    mcp_url,
                    roadmap: setting("ROADMAP_SPACE_ID", ""),
                    roadmap_auto: setting("ROADMAP_AUTO", "") == "1",
                    ideas_space: setting("IDEAS_SPACE_ID", ""),
                    ideas_list: setting("IDEAS_LIST_ID", ""),
                    ideas_development_list: setting("IDEAS_DEVELOPMENT_LIST_ID", ""),
                    signup_open,
                    email_code_only,
                    review: Review::new(&secret(source, "REVIEW_EMAIL")?, &secret(source, "REVIEW_CODE")?)?,
                    operators: setting("OPERATORS", "")
                        .split(',')
                        .map(|id| id.trim().to_string())
                        .filter(|id| !id.is_empty())
                        .collect(),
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
        let calendars = calendars(source, mode, cloud.as_ref())?;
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
            postgres: postgres(source, mode)?,
            s3: s3(source)?,
            files_total: count(source, "FILES_TOTAL", crate::http::FILES_TOTAL)?,
            metrics_port: Some(port(source, "METRICS_PORT", "0")?).filter(|port| *port != 0),
            metrics_bind: setting("METRICS_BIND", "127.0.0.1")
                .parse()
                .map_err(|_| "ONDAERO_HUB_METRICS_BIND is not an address".to_string())?,
            calendars,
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

    const CLOUD: [(&str, &str); 4] = [
        ("MODE", "cloud"),
        ("PUBLIC_URL", "https://hub.example.test"),
        ("SMTP_HOST", "smtp.example.test"),
        ("DATABASE_BACKEND", "sqlite"),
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
    fn the_review_sign_in_is_off_unless_wholly_set() {
        let review = |email: &str, code: &str| {
            let mut pairs = CLOUD.to_vec();
            pairs.extend([("REVIEW_EMAIL", email), ("REVIEW_CODE", code)]);
            parse(&pairs).map(|config| config.cloud.unwrap().review)
        };
        const EMAIL: &str = "Review-0123456789abcdef@example.test";
        assert!(parse(&CLOUD).unwrap().cloud.unwrap().review.is_none());
        assert!(parse(&CLOUD).unwrap().cloud.unwrap().operators.is_empty());
        assert!(review("", "").unwrap().is_none());
        let set = review(EMAIL, "482913").unwrap().unwrap();
        assert_eq!((set.email, set.code), (EMAIL.to_lowercase(), "482913".to_string()));
        for (email, code) in [
            (EMAIL, ""),
            ("", "482913"),
            ("review@example.test", "482913"),
            ("no address, but a long one", "482913"),
            (EMAIL, "48291"),
            (EMAIL, "48291a"),
        ] {
            let error = review(email, code).unwrap_err();
            assert!(!error.contains("4829") && !error.contains("example"), "{error}");
        }
        let mut pairs = CLOUD.to_vec();
        pairs.extend([("REVIEW_EMAIL", EMAIL), ("REVIEW_CODE", "482913")]);
        let shown = format!("{:?}", parse(&pairs).unwrap());
        assert!(!shown.contains("482913") && !shown.to_lowercase().contains("review-0123"));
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

    #[test]
    fn a_cloud_hub_never_takes_a_file_for_its_database_unasked() {
        let cloud = |more: &[(&str, &str)]| {
            let mut pairs: Vec<_> = CLOUD[..3].to_vec();
            pairs.extend(more);
            let mut vars: Vec<(String, String)> = Vec::new();
            for (key, value) in &pairs {
                vars.push((key.to_string(), value.to_string()));
            }
            let vars: Vec<(&str, &str)> = vars.iter().map(|(key, value)| (key.as_str(), value.as_str())).collect();
            parse(&vars)
        };
        let url = ("DATABASE_URL", "postgres://hub:secret@db/ondaero");
        assert!(cloud(&[]).is_err());
        assert!(cloud(&[("DATABASE_BACKEND", "postgres")]).is_err());
        assert!(cloud(&[("DATABASE_BACKEND", "sqlite"), url]).is_err());
        assert!(cloud(&[("DATABASE_BACKEND", "mysql"), url]).is_err());
        assert!(cloud(&[("DATABASE_BACKEND", "sqlite")]).unwrap().postgres.is_none());
        let postgres = cloud(&[("DATABASE_BACKEND", "postgres"), url])
            .unwrap()
            .postgres
            .unwrap();
        assert_eq!((postgres.settings.pool_min, postgres.settings.pool_max), (2, 20));
        assert!(postgres.migrate.is_none() && postgres.migrate_at_start);
        // Never in a log or an error.
        assert!(!format!("{postgres:?}").contains("secret"));
        let wrong = cloud(&[("DATABASE_URL", "mysql://hub:secret@db/x")]).unwrap_err();
        assert!(!wrong.contains("secret"), "{wrong}");
        assert!(cloud(&[url, ("DB_POOL_MIN", "9"), ("DB_POOL_MAX", "4")]).is_err());
        // A self-hosted hub: its file, unless told otherwise.
        assert!(parse(&[]).unwrap().postgres.is_none());
        assert!(parse(&[url]).unwrap().postgres.is_some());
    }

    #[test]
    fn a_bucket_needs_all_of_its_settings() {
        let s3 = [
            ("FILES", "s3"),
            ("S3_ENDPOINT", "https://s3.example.test"),
            ("S3_BUCKET", "files"),
            ("S3_ACCESS_KEY", "a"),
            ("S3_SECRET_KEY", "s"),
        ];
        assert!(parse(&s3).unwrap().s3.is_some());
        assert!(parse(&[]).unwrap().s3.is_none());
        for missing in 1..s3.len() {
            let mut less = s3.to_vec();
            less.remove(missing);
            assert!(parse(&less).is_err());
        }
    }
}

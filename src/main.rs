// SPDX-License-Identifier: GPL-3.0-or-later
//! `ondaero-hub`: runs the hub; its other commands read and change its database (the hub may be running).

use std::process::ExitCode;

use ondaero_hub::config::Config;
use ondaero_hub::store::Store;
use ondaero_hub::{py, tasks};
use serde_json::json;

const USAGE: &str = "\
Usage: ondaero-hub                      run the hub (settings: ONDAERO_HUB_* in the environment, see README.md)
       ondaero-hub --force-mode         run it even if its database was last run in the other mode (MODE)
       ondaero-hub healthcheck          check the local API or cloud listener and SQLite
       ondaero-hub devices              list the devices in the hub's database, as JSON
       ondaero-hub users                list the people
       ondaero-hub user add NAME        a new person, with a space and a list of their own
       ondaero-hub user rename ID NAME  a person's name (1 to 40 characters)
       ondaero-hub user email ID EMAIL  a person's e-mail ('' removes it)
       ondaero-hub device person DEVICE PERSON
                                        the device is that person's from now on (restart the hub after it)
       ondaero-hub token add [--user ID] [--name NAME] [--write] [--days N]
                                        an API/MCP token (it only reads unless --write); shown once
       ondaero-hub tokens               list the tokens (never the tokens themselves)
       ondaero-hub token revoke ID      revoke a token
       ondaero-hub signin-code [--user ID] [--write]
                                        a one-time code (ten minutes) to connect an MCP client with OAuth
       ondaero-hub admin stats | account find EMAIL | account show|disable|enable ID | device remove ID
                                        a cloud hub's operator commands, through the running hub
                                        (ONDAERO_HUB_ADMIN_TOKEN, ONDAERO_HUB_ADMIN_PORT)
       ondaero-hub --version
A person is the hub's first one unless --user names another (ondaero-hub users); a cloud hub needs --user.";

fn healthcheck(config: &Config) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream};
    use std::time::Duration;

    let (bind, port) = if config.cloud.is_some() {
        (config.bind.unwrap_or(Ipv4Addr::LOCALHOST.into()), config.http_port)
    } else {
        (config.api_bind, config.api_port.ok_or("the API is disabled")?)
    };
    let host = match bind {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let timeout = Duration::from_secs(2);
    let probe = || -> std::io::Result<bool> {
        let mut client = TcpStream::connect_timeout(&(host, port).into(), timeout)?;
        client.set_read_timeout(Some(timeout))?;
        client.set_write_timeout(Some(timeout))?;
        client.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut status = String::new();
        BufReader::new(client).read_line(&mut status)?;
        Ok(status.starts_with("HTTP/1.1 200 "))
    };
    probe()
        .map_err(|e| e.to_string())?
        .then_some(())
        .ok_or_else(|| "unhealthy".into())
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,hyper=warn".into()),
        )
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("ondaero-hub: {error}");
            return ExitCode::FAILURE;
        }
    };
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match words.as_slice() {
        [] | ["--force-mode"] => {
            let config = Config {
                force_mode: !words.is_empty(),
                ..config
            };
            tokio::runtime::Runtime::new()
                .map_err(|error| error.to_string())
                .and_then(|runtime| runtime.block_on(ondaero_hub::serve(config)))
        }
        ["healthcheck"] => healthcheck(&config),
        ["admin", rest @ ..] => admin(&config, rest),
        ["--version" | "-V"] => {
            println!("ondaero-hub {}", ondaero_hub::VERSION);
            Ok(())
        }
        ["devices"] => with_store(&config, |store| {
            let listed: Vec<_> = store.devices()?.iter().map(|device| device.public(false)).collect();
            Ok(json!({"devices": listed}))
        }),
        ["users"] => with_store(&config, |store| Ok(json!({"users": tasks::users(store.connection())?}))),
        ["user", "add", name] => with_store(&config, |store| {
            let (user, space, list) = tasks::add_user(store.connection(), name)?;
            Ok(json!({"user_id": user, "space_id": space, "list_id": list}))
        }),
        ["user", "rename", id, name] => with_store(&config, |store| {
            tasks::set_profile(store.connection(), id, Some(name), None)
        }),
        ["user", "email", id, email] => with_store(&config, |store| {
            tasks::set_profile(store.connection(), id, None, Some(email))
        }),
        ["device", "person", device, person] => with_store(&config, |store| {
            if tasks::user_name(store.connection(), person)?.is_none() {
                return Err(tasks::Error::NotFound("person"));
            }
            let changed = store
                .connection()
                .execute("UPDATE devices SET user_id = ? WHERE id = ?", [person, device])?;
            if changed == 0 {
                return Err(tasks::Error::NotFound("device"));
            }
            Ok(
                json!({"device": device, "person_id": person, "restart": "the running hub learns it when it starts again"}),
            )
        }),
        ["tokens"] => with_store(&config, |store| {
            Ok(json!({"tokens": tasks::tokens(store.connection(), None)?}))
        }),
        ["token", "revoke", id] => with_store(&config, |store| {
            if tasks::revoke_token(store.connection(), None, id)? {
                Ok(json!({"revoked": id}))
            } else {
                Err(tasks::Error::NotFound("token"))
            }
        }),
        ["token", "add", rest @ ..] => {
            options(rest, &["--user", "--name", "--days"], &["--write"]).and_then(|options| {
                with_store(&config, |store| {
                    let user = user_of(store, &options, config.cloud.is_some())?;
                    let days = match options.get("--days") {
                        Some(days) => Some(
                            days.parse::<i64>()
                                .ok()
                                .filter(|days| (1..=3650).contains(days))
                                .ok_or_else(|| tasks::invalid("--days", "from 1 to 3650"))?,
                        ),
                        None => None,
                    };
                    let expires = days.map(|days| ondaero_hub::store::now_ms() + days * 24 * 3600 * 1000);
                    let name = options.get("--name").map_or("API", String::as_str);
                    let (mut shown, token) = tasks::add_token(
                        store.connection(),
                        &user,
                        name,
                        options.contains_key("--write"),
                        expires,
                    )?;
                    shown["token"] = json!(token);
                    Ok(shown)
                })
            })
        }
        ["signin-code", ..] if config.cloud.is_some() => Err("a cloud hub has no MCP or OAuth sign-in".to_string()),
        ["signin-code", rest @ ..] => options(rest, &["--user"], &["--write"]).and_then(|options| {
            with_store(&config, |store| {
                let user = user_of(store, &options, config.cloud.is_some())?;
                let code =
                    ondaero_hub::api::oauth::signin_code(store.connection(), &user, options.contains_key("--write"))?;
                Ok(json!({"code": code, "user_id": user, "expires_in": 600, "write": options.contains_key("--write")}))
            })
        }),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ondaero-hub: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `ondaero-hub admin …`: a request to the running cloud hub's operator listener, with ONDAERO_HUB_ADMIN_TOKEN.
fn admin(config: &Config, words: &[&str]) -> Result<(), String> {
    let cloud = config
        .cloud
        .as_ref()
        .ok_or("admin is for a cloud hub (ONDAERO_HUB_MODE=cloud)")?;
    let token = cloud
        .admin_token
        .as_deref()
        .ok_or("ONDAERO_HUB_ADMIN_TOKEN is not set")?;
    let port = cloud
        .admin_port
        .ok_or("ONDAERO_HUB_ADMIN_PORT is 0: the operator listener is off")?;
    let (method, path, body) = ondaero_hub::admin::request_of(words).ok_or_else(|| USAGE.to_string())?;
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    let (status, text) = runtime.block_on(ondaero_hub::admin::call(port, token, method, &path, body))?;
    if status >= 400 {
        return Err(format!("{status}: {}", text.trim()));
    }
    println!("{}", text.trim());
    Ok(())
}

type Options = std::collections::HashMap<String, String>;

/// `--name value` pairs and bare `--flag`s.
fn options(words: &[&str], valued: &[&str], flags: &[&str]) -> Result<Options, String> {
    let mut found = Options::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        if flags.contains(word) {
            found.insert((*word).into(), String::new());
        } else if valued.contains(word) {
            let value = words.next().ok_or(format!("{word} needs a value"))?;
            found.insert((*word).into(), (*value).into());
        } else {
            return Err(format!("unknown option {word}\n{USAGE}"));
        }
    }
    Ok(found)
}

fn user_of(store: &Store, options: &Options, cloud: bool) -> Result<String, tasks::Error> {
    match options.get("--user") {
        Some(user) => {
            tasks::user_name(store.connection(), user)?.ok_or(tasks::Error::NotFound("user"))?;
            Ok(user.clone())
        }
        // A cloud hub's first person is nobody's: the operator names the account.
        None if cloud => Err(tasks::invalid("--user", "a cloud hub needs --user ID")),
        None => Ok(store.first_user()?),
    }
}

/// Opens the database (making the newest tables if they are not there), does `work` and prints its answer.
fn with_store(
    config: &Config,
    work: impl FnOnce(&Store) -> Result<serde_json::Value, tasks::Error>,
) -> Result<(), String> {
    let store = Store::open_in(&config.db, config.mode).map_err(|error| format!("the database: {error}"))?;
    let value = work(&store).map_err(|error| match error {
        tasks::Error::NotFound(what) => format!("no such {what}"),
        tasks::Error::Invalid { field, message } => format!("{field}: {message}"),
        tasks::Error::Db(error) => format!("the database: {error}"),
        tasks::Error::EmailTaken => "email: another person on this hub has it".to_string(),
        other => format!("{other:?}"),
    })?;
    println!("{}", py::dumps(&value, false));
    Ok(())
}

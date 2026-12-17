// SPDX-License-Identifier: GPL-3.0-or-later
//! `ondaero-hub`: runs the hub. `ondaero-hub devices`: lists the devices in its database, as JSON.

use std::process::ExitCode;

use ondaero_hub::config::Config;

const USAGE: &str = "\
Usage: ondaero-hub            run the hub (settings: ONDAERO_HUB_* in the environment, see README.md)
       ondaero-hub devices    list the devices in the hub's database, as JSON
       ondaero-hub --version";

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
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => tokio::runtime::Runtime::new()
            .map_err(|error| error.to_string())
            .and_then(|runtime| runtime.block_on(ondaero_hub::serve(config))),
        ["devices"] => devices(&config),
        ["--version" | "-V"] => {
            println!("ondaero-hub {}", ondaero_hub::VERSION);
            Ok(())
        }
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

/// The devices as `GET /v1/devices` gives them (none online: the hub is not asked).
fn devices(config: &Config) -> Result<(), String> {
    let store = ondaero_hub::store::Store::open(&config.db).map_err(|error| format!("the database: {error}"))?;
    let devices = store.devices().map_err(|error| format!("the database: {error}"))?;
    let listed: Vec<_> = devices.iter().map(|device| device.public(false)).collect();
    println!(
        "{}",
        ondaero_hub::py::dumps(&serde_json::json!({"devices": listed}), false)
    );
    Ok(())
}

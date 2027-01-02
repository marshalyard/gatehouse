//! gatehouse: the API gateway.

use std::process::ExitCode;
use std::time::Duration;

use gatehouse::config::{self, Channel, Config, Loaded, Own};
use gatehouse::server::{Reload, Server};
use gatehouse::signalbox::{self, Checking};
use telegraph::log::Shipper;
use telegraph::{info, process, warn};
use tokio::sync::oneshot;

const USAGE: &str = "usage:
  gatehouse run <config.yaml>
  gatehouse check <config.yaml>
  gatehouse --version | --help";

/// How long the document of an API may be read.
const CHECK: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["--version" | "-V"] => {
            println!("gatehouse {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["check", path] => load(path).map(|config| print!("{}", table(&config))),
        ["run", path] => run(path),
        // Not for people: what `run` has a document read by.
        ["check-api"] => {
            signalbox::check_api(std::io::stdin().lock()).map(|answer| println!("{answer}"))
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

fn load(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    config::load(&text, &|name| std::env::var(name).ok())
        .map_err(|problems| format!("{path}:\n{problems}"))
}

/// What can be served of the file. What is wrong in one route or API is said, and leaves it as it was.
fn load_over(path: &str, previous: Option<&Config>) -> Result<(Config, Reload), String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let Loaded { config, problems } =
        config::load_over(&text, &|name| std::env::var(name).ok(), previous)
            .map_err(|problems| format!("{path}:\n{problems}"))?;
    for problem in &problems {
        warn!("{problem}");
    }
    if problems.is_empty() {
        return Ok((config, Reload::Whole));
    }
    warn!("the routes and APIs named above are as they were, or unavailable if they are new");
    Ok((config, Reload::Partly))
}

/// What is open to whom, which `check` shows before it is served.
fn table(config: &Config) -> String {
    let mut table = String::new();
    for route in &config.routes {
        let below = if route.below { "/*" } else { "" };
        let methods = route.methods.as_ref().map(|methods| {
            let names: Vec<&str> = methods.iter().map(|method| method.as_str()).collect();
            names.join(",")
        });
        let to = match &route.own {
            Some(Own::Document(_)) => "its API's document".to_string(),
            Some(Own::Unavailable) => "nothing".to_string(),
            Some(Own::Channel(Channel::All)) => "the events sent to it".to_string(),
            Some(Own::Channel(Channel::Own)) => "the user's events sent to it".to_string(),
            None => match &route.event {
                Some(event) => format!("event {}", event.kind),
                None => format!("{}/{}", route.tenant, route.to),
            },
        };
        table.push_str(&format!(
            "{:<14} {} {}{}{below} -> {to}\n",
            route.access.name(),
            methods.as_deref().unwrap_or("*"),
            route.host,
            route.path,
        ));
    }
    if config.signalbox.is_some() {
        table.push_str("signalbox says what is served\n");
    } else if table.is_empty() {
        table.push_str("no routes\n");
    }
    for note in &config.notes {
        table.push_str(&format!("{note}\n"));
    }
    table
}

fn run(path: &str) -> Result<(), String> {
    let (config, _) = load_over(path, None)?;
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    let result = runtime.block_on(serve(path, config));
    runtime.shutdown_background();
    result
}

async fn serve(path: &str, mut config: Config) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("cannot start: {error}");
    let server = Server::start(&config).await.map_err(failed)?;
    let started_with = config.stationmaster.clone();
    let own = server.identity();
    let shipper = match &config.logbook {
        Some(logbook) => {
            let shipper = Shipper::start(&logbook.url, "gatehouse", own.clone())
                .map_err(|error| format!("cannot start: logbook: {error}"))?;
            telegraph::log::send_to(shipper.clone());
            Some(shipper)
        }
        None => None,
    };
    if let Some(own) = &own {
        info!("{} has the public key {}", own.name, own.key.public());
    }
    // Installed before saying we are listening; until then a signal ends the process.
    let (mut hang_up, mut end) = process::signals().map_err(failed)?;
    let state = server.state();
    let address = server.local_addr().map_err(failed)?;
    let manage = server.manage_addr().map_err(failed)?;
    info!("listening on {address}; health and metrics on {manage}");
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    let following = match (&config.signalbox, own) {
        (Some(_), Some(own)) => {
            let checking = Checking {
                program: std::env::current_exe().map_err(failed)?,
                time: CHECK,
            };
            // All that was saved is read before anything is served.
            let followed = tokio::select! {
                followed = signalbox::follow(&config, state.clone(), own, checking) => followed,
                () = end.asked() => return Ok(()),
            };
            let (served, follow) = followed.map_err(failed)?;
            Some((served, tokio::spawn(follow)))
        }
        _ => None,
    };
    loop {
        tokio::select! {
            () = hang_up.asked() => match load_over(path, Some(&config)) {
                Ok((new, how)) => {
                    if new.stationmaster != started_with {
                        warn!("a change of stationmaster needs a restart");
                    }
                    if new.signalbox != config.signalbox {
                        warn!("a change of signalbox needs a restart");
                        state.reloaded(Reload::Refused);
                        continue;
                    }
                    config = new;
                    match &following {
                        Some((served, _)) => {
                            let (served, config) = (served.clone(), config.clone());
                            // Reads all documents again, which may take a moment.
                            let _ = tokio::task::spawn_blocking(move || served.rebase(config)).await;
                        }
                        None => {
                            state.reload(config.clone());
                            state.forget();
                        }
                    }
                    state.reloaded(how);
                    info!("reloaded {path}");
                }
                Err(problem) => {
                    warn!("kept the old config: {problem}");
                    state.reloaded(Reload::Refused);
                }
            },
            () = end.asked() => break,
        }
    }
    info!("stopping");
    if let Some((_, follow)) = &following {
        follow.abort();
    }
    let _ = stop.send(());
    let finish = async {
        let _ = server.await;
    };
    end.finish(finish, "cutting off requests that still run")
        .await;
    if let Some(shipper) = &shipper {
        shipper.flush().await;
    }
    Ok(())
}

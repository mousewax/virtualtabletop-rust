use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use clap::Parser;
use tokio::net::TcpListener;

use vtt_server::app::AppState;
use vtt_server::config::Config;
use vtt_server::logging;

#[derive(Parser, Debug)]
#[command(
    name = "virtualtabletop-server",
    about = "Server for virtualtabletop.io"
)]
struct Cli {
    /// Override the HTTP listen port (also reads PORT env var, then config.json).
    #[arg(long, env = "PORT")]
    port: Option<u16>,

    /// Repository root directory containing client/, assets/, library/, config.template.json.
    #[arg(long)]
    root: Option<PathBuf>,

    /// Migrate a game JSON file to the latest format version and print it to stdout.
    #[arg(long)]
    update_gamefile: Option<PathBuf>,
}

fn run_update_gamefile(path: &PathBuf) -> i32 {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    let mut value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("Not valid JSON: {err}");
            return 1;
        }
    };
    if let Some(obj) = value.as_object_mut() {
        let has_meta = obj.get("_meta").is_some_and(|m| m.is_object());
        if has_meta {
            let mut candidate = obj.clone();
            if vtt_server::updater::update_file(&mut candidate).is_ok() {
                *obj = candidate;
            }
        }
    }
    match serde_json::to_string(&value) {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Some(path) = cli.update_gamefile.as_ref() {
        std::process::exit(run_update_gamefile(path));
    }

    logging::init_tracing();
    let root = match cli.root {
        Some(p) => p,
        None => match std::env::current_dir() {
            Ok(p) => p,
            Err(err) => {
                logging::log_fatal(&format!(
                    "ERROR - Failed to determine working directory: {err}"
                ));
                std::process::exit(1);
            }
        },
    };

    let config = match Config::load(root, cli.port) {
        Ok(c) => c,
        Err(err) => {
            logging::log_fatal(&format!("ERROR - Failed to load configuration: {err:#}"));
            std::process::exit(1);
        }
    };

    let port = config.port();
    let port_source = config.port_source_label();

    let state = match AppState::initialize(config) {
        Ok(s) => s,
        Err(err) => {
            logging::log_fatal(&format!(
                "ERROR - Failed to initialize server state: {err:#}"
            ));
            std::process::exit(1);
        }
    };

    let app = vtt_server::create_app(state.clone());

    // Match Node's default dual-stack bind (falls back to IPv4 if IPv6 is unavailable).
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let listener = match TcpListener::bind(v6_addr).await {
        Ok(l) => l,
        Err(err) => match err.kind() {
            std::io::ErrorKind::AddrInUse => {
                logging::log_fatal(&format!(
                    "ERROR - Port {port} is already in use. Stop the program listening on it or set a different port via {port_source}. If you just restarted VirtualTabletop, wait a few seconds and try again."
                ));
                std::process::exit(1);
            }
            std::io::ErrorKind::PermissionDenied => {
                logging::log_fatal(&format!(
                    "ERROR - Not allowed to listen on port {port}. Ports below 1024 usually require root privileges. Run VirtualTabletop with sudo, put it behind a reverse proxy, or set a different port via {port_source}."
                ));
                std::process::exit(1);
            }
            _ => match TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await {
                Ok(l) => l,
                Err(v4_err) => {
                    logging::log_fatal(&format!(
                        "ERROR - GENERIC listening on port {port} - {v4_err}"
                    ));
                    std::process::exit(1);
                }
            },
        },
    };

    let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    logging::log(&format!("Listening on {bound_port}"));

    // Start the 60s room autosave loop only after binding succeeded (matching server.mjs).
    let autosave_state = state.clone();
    let autosave_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        // Skip the immediate first tick.
        interval.tick().await;
        loop {
            interval.tick().await;
            autosave_state.rooms.autosave_all().await;
            if let Err(err) = autosave_state.statistics.write_to_filesystem() {
                logging::log(&format!("ERROR - autosave statistics failed: {err}"));
            }
        }
    });

    if let Err(err) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(state.shutdown_notify.clone()))
    .await
    {
        logging::log_fatal(&format!("ERROR - HTTP server - {err}"));
        autosave_task.abort();
        std::process::exit(1);
    }

    autosave_task.abort();
    state.rooms.unload_all().await;
    if let Err(err) = state.statistics.write_to_filesystem() {
        logging::log(&format!("ERROR - shutdown statistics write failed: {err}"));
    }
}

async fn shutdown_signal(notify: std::sync::Arc<tokio::sync::Notify>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
        () = notify.notified() => {},
    }
}

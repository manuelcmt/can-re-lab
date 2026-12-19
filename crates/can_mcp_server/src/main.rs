mod http;
mod mcp;
mod profiles;
mod re_tools;
mod sim;
mod state;
mod tools;
mod wizard;

use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser;

use crate::state::AppState;

/// CAN Lab MCP server: ingests gs_usb frames from the browser WebUSB driver and exposes
/// reverse-engineering tools to an LLM over MCP (stdio and/or Streamable HTTP at /mcp).
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Address for the HTTP server (/ws frame bridge, /mcp, /api/*). Keep it on loopback.
    #[arg(long, default_value = "127.0.0.1:8765")]
    listen: SocketAddr,
    /// Also serve MCP over stdin/stdout (for desktop MCP hosts that spawn the server).
    #[arg(long)]
    stdio: bool,
    /// Feed the engine from a built-in simulated vehicle instead of (or in addition to) hardware.
    #[arg(long)]
    simulate: bool,
    /// Nominal bus bitrate used for bus-load estimates (overridden by the bridge hello message).
    #[arg(long)]
    bitrate: Option<u32>,
    /// Extra browser origins allowed to use /ws and /mcp (loopback origins are always allowed).
    #[arg(long = "allow-origin")]
    allow_origins: Vec<String>,
    /// Directory where finished recordings are saved and loaded from at startup.
    #[arg(long, default_value = "recordings")]
    data_dir: std::path::PathBuf,
    /// Directory of the vehicle profiles (a DBC plus details each); the active one decodes the bus.
    #[arg(long, default_value = "profiles")]
    profiles_dir: std::path::PathBuf,
    /// Keep recordings and the DBC in memory only (no recordings or profiles saved or loaded).
    #[arg(long)]
    no_persist: bool,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let state = Arc::new(AppState::new(args.bitrate, args.allow_origins));
    if !args.no_persist {
        match state.load_recordings(args.data_dir.clone()) {
            Ok(n) => eprintln!("[can-mcp] recordings saved in {} ({n} loaded)", args.data_dir.display()),
            Err(e) => eprintln!("[can-mcp] recordings not persisted: {e}"),
        }
        match profiles::ProfileStore::open(args.profiles_dir.clone()) {
            Ok(store) => {
                let active = store.active.clone();
                *state.profiles.lock().unwrap() = Some(store);
                if let Some(a) = active {
                    match state.activate_profile(Some(&a)) {
                        Ok(v) => eprintln!("[can-mcp] vehicle profile '{a}' active ({} signals)", v["dbc_signals"]),
                        Err(e) => eprintln!("[can-mcp] could not load profile '{a}': {e}"),
                    }
                }
            }
            Err(e) => eprintln!("[can-mcp] profiles disabled: {e}"),
        }
    }

    if args.simulate {
        state
            .engine()
            .set_bitrate(Some(args.bitrate.unwrap_or(500_000)));
        tokio::spawn(sim::run(state.clone()));
        eprintln!("[can-mcp] simulated vehicle enabled (POST /sim to drive it)");
    }

    let listener = match tokio::net::TcpListener::bind(args.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[can-mcp] cannot bind {}: {e}", args.listen);
            std::process::exit(1);
        }
    };
    eprintln!(
        "[can-mcp] listening on http://{} (ws: /ws, mcp: /mcp)",
        args.listen
    );
    let app = http::router(state.clone(), args.simulate);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    if args.stdio {
        mcp::serve_stdio(state).await;
        eprintln!("[can-mcp] stdin closed, exiting");
    } else {
        tokio::select! {
            r = server => { if let Ok(Err(e)) = r { eprintln!("[can-mcp] server error: {e}"); } }
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

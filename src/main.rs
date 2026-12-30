//! pkgrelay: a package proxy for private forges.
//!
//! `pkgrelay serve` runs the daemon (package protocols over HTTP, a control socket for the TUI).
//! `pkgrelay tui` attaches to a running daemon. `pkgrelay check-config` validates a config file.

mod cache;
mod config;
mod control;
mod ecosystem;
mod error;
mod server;
mod telemetry;
mod token;
mod tui;
mod upstream;

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the proxy daemon.
    Serve {
        /// Config file [default: ~/.config/pkgrelay/pkgrelay.toml]
        #[arg(long, env = "PKGRELAY_CONFIG")]
        config: Option<PathBuf>,
        /// Draw the daemon's own flow view (topology, logs, traces) in this terminal.
        #[arg(long)]
        flow: bool,
    },
    /// Attach the TUI to a running daemon.
    Tui {
        /// Control socket [default: /run/pkgrelay/control.sock if present, else
        /// $XDG_RUNTIME_DIR/pkgrelay/control.sock]
        #[arg(long, env = "PKGRELAY_SOCKET")]
        socket: Option<PathBuf>,
    },
    /// Parse and validate a config file and print where everything resolves to.
    CheckConfig {
        #[arg(long, env = "PKGRELAY_CONFIG")]
        config: Option<PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    match cli.cmd {
        Cmd::Serve { config, flow } => {
            let path = config.unwrap_or_else(config::default_config_path);
            rt.block_on(server::run(&path, flow))
        }
        Cmd::Tui { socket } => {
            let socket = socket.unwrap_or_else(default_socket);
            let (_guard, flow) =
                telemetry::init(&config::state_dir(), "tui", &telemetry::tui_topology(), false)?;
            rt.block_on(tui::run(socket, flow))
        }
        Cmd::CheckConfig { config } => {
            let path = config.unwrap_or_else(config::default_config_path);
            let c = config::Config::load(&path)?;
            println!("config     {}", path.display());
            println!("listen     {}", c.listen);
            println!("socket     {}", c.socket().display());
            println!("cache_dir  {}", c.cache_dir().display());
            println!("log_dir    {}", c.log_dir().display());
            for u in &c.upstreams {
                let token = u.token.as_ref().map_or_else(|| "none".into(), token::TokenSource::describe);
                println!("upstream   {} {} {} token={}", u.name, u.kind.as_str(), u.host()?, token);
            }
            if let Some(go) = &c.go {
                println!("go         mount {}", go.mount);
                for r in &go.routes {
                    println!("  route    {}* -> {} (project prefix {:?}, artifactory_compat {})", r.prefix, r.upstream, r.project_prefix, r.artifactory_compat);
                }
                for m in &go.modules {
                    println!("  module   {} -> {}:{} subdir {:?}", m.path, m.upstream, m.project, m.subdir);
                }
            }
            if c.upstreams.is_empty() {
                bail!("no upstreams configured");
            }
            Ok(())
        }
    }
}

fn default_socket() -> PathBuf {
    let system = PathBuf::from(config::SYSTEM_SOCKET);
    if system.exists() { system } else { config::user_socket() }
}

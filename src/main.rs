//! Entrypoint for the `inkling-dots` HTTP/WebSocket viewer and agent server.

use std::io::{self, BufRead, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use inkling_dots::auth::{write_auth_file, HubDesktopAuth};
use inkling_dots::config;
use inkling_dots::server::{self, AppState};

#[derive(Debug, Parser)]
#[command(name = "inkling-dots", about = "Authenticated VM viewer and Inkling Dots desktop agent server")]
struct Cli {
    /// Override bind host (defaults to DUET_BIND_HOST / 127.0.0.1).
    #[arg(long)]
    host: Option<String>,

    /// Override bind port (defaults to DUET_BIND_PORT / 8815).
    #[arg(long)]
    port: Option<u16>,

    /// Write/update a viewer-auth.json scrypt credential file and exit.
    #[arg(long, value_name = "PATH")]
    set_password: Option<PathBuf>,

    /// Username for --set-password (defaults to duet).
    #[arg(long, default_value = "duet")]
    user: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    if let Some(auth_path) = cli.set_password {
        let password = prompt_password()?;
        write_auth_file(&auth_path, &cli.user, &password)
            .with_context(|| format!("failed to write auth file {}", auth_path.display()))?;
        println!("Saved viewer credentials for {} to {}", cli.user, auth_path.display());
        return Ok(());
    }
    let mut cfg = config::load_config();
    if let Some(host) = cli.host {
        cfg.bind_host = host;
    }
    if let Some(port) = cli.port {
        cfg.bind_port = port;
    }

    cfg.ensure_dirs().context("failed to create runtime directories")?;

    let loopback = matches!(cfg.bind_host.as_str(), "127.0.0.1" | "localhost" | "::1");
    let auth = if cfg.auth_file.is_file() {
        Some(Arc::new(
            HubDesktopAuth::from_file(&cfg.auth_file)
                .with_context(|| format!("failed to load auth file {}", cfg.auth_file.display()))?,
        ))
    } else {
        None
    };

    if auth.is_none() && !loopback {
        bail!(
            "Refusing to listen on {} without a password: run install.sh --set-password",
            cfg.bind_host
        );
    }

    let cfg = Arc::new(cfg);
    let agent = Arc::new(server::create_agent(&cfg));

    let state = AppState::new(cfg.clone(), auth, agent.clone());
    let workers = state.workers.clone();
    {
        let workers = workers.clone();
        tokio::spawn(async move { workers.restore().await });
    }
    let app = server::build_router(state);

    let bind_addr = format!("{}:{}", cfg.bind_host, cfg.bind_port);
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind {bind_addr}"))?;

    info!(
        "inkling-dots listening on http://{} (transport={})",
        bind_addr, cfg.transport
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server error")?;

    workers.shutdown().await;
    agent.shutdown().await;
    info!("inkling-dots stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!("Failed to install Ctrl+C handler: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                warn!("Failed to install SIGTERM handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received");
}

fn prompt_password() -> Result<String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        let pw = line.trim_end_matches(&['\r', '\n'][..]).to_string();
        if pw.is_empty() {
            bail!("password cannot be empty");
        }
        return Ok(pw);
    }

    let read_hidden = |prompt: &str| -> Result<String> {
        print!("{prompt}");
        io::stdout().flush()?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = io::stdin().as_raw_fd();
            let mut orig = unsafe { std::mem::zeroed::<libc::termios>() };
            let has_termios = unsafe { libc::tcgetattr(fd, &mut orig) } == 0;
            if has_termios {
                let mut noecho = orig;
                noecho.c_lflag &= !libc::ECHO;
                unsafe { libc::tcsetattr(fd, libc::TCSANOW, &noecho) };
            }
            let mut line = String::new();
            let res = io::stdin().lock().read_line(&mut line);
            if has_termios {
                unsafe { libc::tcsetattr(fd, libc::TCSANOW, &orig) };
            }
            println!();
            res?;
            Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
        }
        #[cfg(not(unix))]
        {
            let mut line = String::new();
            io::stdin().lock().read_line(&mut line)?;
            println!();
            Ok(line.trim_end_matches(&['\r', '\n'][..]).to_string())
        }
    };

    let pw1 = read_hidden("New viewer password: ")?;
    if pw1.is_empty() {
        bail!("password cannot be empty");
    }
    let pw2 = read_hidden("Confirm password: ")?;
    if pw1 != pw2 {
        bail!("passwords do not match");
    }
    Ok(pw1)
}

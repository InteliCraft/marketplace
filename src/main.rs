//! `intelicraft-marketplace`: the server and its operator commands.

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use intelicraft_marketplace::{
    AppState, Config, admin, background,
    config::{self, GitHubConfig},
    db,
    github::GitHub,
    routes,
    signing::IndexSigner,
};
use tracing_subscriber::EnvFilter;

/// The Intelicraft plugin marketplace server.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server. Settings come from the environment; see
    /// docs/deployment.md.
    Serve,
    /// Create the key that signs the index, and print its public half.
    Keygen {
        /// Where to write the key. The file must not exist.
        path: PathBuf,
    },
    /// Operator commands, run against the server's database.
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Take a plugin out of the index.
    Hide {
        /// The plugin id.
        id: String,
    },
    /// Put a hidden plugin back.
    Unhide {
        /// The plugin id.
        id: String,
    },
    /// Withdraw a version.
    Yank {
        /// The plugin id.
        id: String,
        /// The version, without `v`.
        version: String,
    },
    /// Mark a GitHub user or organisation as a verified publisher.
    VerifyOwner {
        /// The GitHub login.
        login: String,
    },
    /// Print totals.
    Stats,
    /// Write a consistent copy of the live database.
    Backup {
        /// Where to write it. The file must not exist.
        path: PathBuf,
    },
    /// Publish an existing release without a CI token; the attestation is
    /// still required.
    ImportRelease {
        /// The plugin id.
        id: String,
        /// The release tag.
        tag: String,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    match Cli::parse().command {
        Command::Serve => serve().await,
        Command::Keygen { path } => keygen(&path),
        Command::Admin { command } => {
            println!("{}", run_admin(command).await?);
            Ok(())
        }
    }
}

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let bind = config.bind;
    let state = AppState::new(config).await?;
    let background = tokio::spawn(background::run(state.clone()));

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot listen on {bind}"))?;
    tracing::info!(%bind, "listening");
    axum::serve(
        listener,
        routes::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await?;

    background.abort();
    state.db.close().await;
    Ok(())
}

/// Resolves on SIGINT or SIGTERM.
async fn shutdown() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = interrupt => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = interrupt.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = interrupt.await;
    }
}

fn keygen(path: &std::path::Path) -> anyhow::Result<()> {
    let signer = IndexSigner::generate();
    signer.write_new(path)?;
    println!("wrote {}", path.display());
    println!("public key: {}", signer.public_key_base64());
    println!("key id:     {}", signer.key_id());
    Ok(())
}

async fn run_admin(command: AdminCommand) -> anyhow::Result<String> {
    let db = db::open(&config::database_path(&config::env)).await?;
    let result = match command {
        AdminCommand::Hide { id } => admin::set_hidden(&db, &id, true).await,
        AdminCommand::Unhide { id } => admin::set_hidden(&db, &id, false).await,
        AdminCommand::Yank { id, version } => admin::yank(&db, &id, &version).await,
        AdminCommand::VerifyOwner { login } => admin::verify_owner(&db, &login).await,
        AdminCommand::Stats => admin::stats(&db).await,
        AdminCommand::Backup { path } => admin::backup(&db, &path).await,
        AdminCommand::ImportRelease { id, tag } => {
            let github = GitHub::new(GitHubConfig::from_lookup(&config::env)?)?;
            admin::import_release(&db, &github, &id, &tag).await
        }
    };
    db.close().await;
    result
}

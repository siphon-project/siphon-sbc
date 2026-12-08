//! The siphon-sbc binary.
//!
//! ```text
//! siphon-sbc serve --config <path>         run the controller and its API
//! siphon-sbc migrate --config <path>       bring the database schema up to this release, then exit
//! siphon-sbc check-config --config <path>  read and validate the configuration, then exit
//! siphon-sbc tenant create --config <path> --slug <slug> --name <name>
//! siphon-sbc tenant list --config <path>
//! siphon-sbc tenant suspend --config <path> <slug>
//! siphon-sbc tenant activate --config <path> <slug>
//! siphon-sbc --version
//! ```
//!
//! `serve` migrates on start as well. Migrations run under an advisory lock and refuse to apply what
//! a still-running older release could not run against, so replicas starting together are safe;
//! `migrate` exists so a deployment can run the step on its own, before any replica starts.
//!
//! The `tenant` commands run as the command line itself ([`Actor::Cli`]) in the platform scope: they
//! print one line per result, write an audit entry with every change, and exit non-zero with the
//! error on standard error otherwise. They need a migrated database and say so when it is not.

mod command;

use std::process::ExitCode;
use std::time::Duration;

use command::{Command, ParseError};
use siphon_sbc_api::{AppState, router};
use siphon_sbc_core::audit::Actor;
use siphon_sbc_core::config::Config;
use siphon_sbc_core::db::Database;
use siphon_sbc_core::instances::{self, HEARTBEAT_EVERY, Registration};
use siphon_sbc_core::migrate::{MIGRATIONS, latest_version, migrate, schema_version};
use siphon_sbc_core::scope::Scope;
use siphon_sbc_core::tenants::{self, StatusChange, TenantName, TenantSlug};
use tracing_subscriber::EnvFilter;

/// This build's release, recorded in the instance registry.
const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// How many times to wait two seconds for the database at start: a minute, enough for a primary to
/// restart or a standby to be promoted.
const DATABASE_ATTEMPTS: u32 = 30;

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error(transparent)]
    Core(#[from] siphon_sbc_core::error::Error),
    #[error(transparent)]
    DatabaseSetup(#[from] siphon_sbc_core::db::DatabaseSetupError),
    #[error(transparent)]
    Migration(#[from] siphon_sbc_core::migrate::MigrationError),
    #[error("cannot listen on {address}: {source}")]
    Listen {
        address: std::net::SocketAddr,
        source: std::io::Error,
    },
    #[error("the HTTP server failed: {0}")]
    Serve(std::io::Error),
    #[error(
        "the database is at schema {found}, this release needs {needed}: run `siphon-sbc migrate` first"
    )]
    NotMigrated { found: i32, needed: i32 },
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let command = match Command::parse(&arguments) {
        Ok(command) => command,
        Err(ParseError::Help) => {
            println!("{}", command::USAGE);
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("siphon-sbc: {error}\n\n{}", command::USAGE);
            return ExitCode::from(2);
        }
    };
    if let Command::Version = command {
        println!("siphon-sbc {RELEASE}");
        return ExitCode::SUCCESS;
    }
    init_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "cannot start the async runtime");
            return ExitCode::FAILURE;
        }
    };
    let administrative = command.is_tenant_command();
    match runtime.block_on(run(command)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if administrative {
                eprintln!("siphon-sbc: {error}");
            }
            tracing::error!(%error, "siphon-sbc stopped");
            ExitCode::FAILURE
        }
    }
}

/// JSON lines on stdout, for the cluster's log collection. `RUST_LOG` sets the filter; `info` when
/// it is unset or unreadable.
fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_current_span(false)
        .init();
}

async fn run(command: Command) -> Result<(), RunError> {
    match command {
        Command::CheckConfig { config } => {
            let config = Config::load(&config)?;
            // The pool is built but never connects: this checks the URL, password file and CA file.
            Database::new(&config.database)?;
            tracing::info!(node = config.node.id.as_str(), "configuration is valid");
            Ok(())
        }
        Command::Migrate { config } => {
            let config = Config::load(&config)?;
            let database = connect(&config).await?;
            apply_migrations(&database).await
        }
        Command::Serve { config } => serve(&Config::load(&config)?).await,
        Command::TenantCreate { config, slug, name } => {
            let slug = TenantSlug::parse(&slug).map_err(siphon_sbc_core::error::Error::from)?;
            let name = TenantName::parse(&name).map_err(siphon_sbc_core::error::Error::from)?;
            let database = migrated_database(&config).await?;
            let tenant =
                tenants::create(&database, &Scope::Platform, &Actor::Cli, &slug, &name).await?;
            println!(
                "created tenant {} ({}) {}",
                tenant.slug, tenant.id, tenant.name
            );
            Ok(())
        }
        Command::TenantList { config } => {
            let database = migrated_database(&config).await?;
            let all = tenants::list(&database, &Scope::Platform).await?;
            for tenant in &all {
                println!(
                    "{}\t{}\t{}\t{}",
                    tenant.slug, tenant.status, tenant.id, tenant.name
                );
            }
            println!("{} tenants", all.len());
            Ok(())
        }
        Command::TenantSuspend { config, slug } => {
            let slug = TenantSlug::parse(&slug).map_err(siphon_sbc_core::error::Error::from)?;
            let database = migrated_database(&config).await?;
            let change = tenants::suspend(&database, &Scope::Platform, &Actor::Cli, &slug).await?;
            println!("{}", describe(&change, "suspended"));
            Ok(())
        }
        Command::TenantActivate { config, slug } => {
            let slug = TenantSlug::parse(&slug).map_err(siphon_sbc_core::error::Error::from)?;
            let database = migrated_database(&config).await?;
            let change = tenants::activate(&database, &Scope::Platform, &Actor::Cli, &slug).await?;
            println!("{}", describe(&change, "active"));
            Ok(())
        }
        // Answered in main before the runtime starts.
        Command::Version => Ok(()),
    }
}

async fn connect(config: &Config) -> Result<Database, RunError> {
    let database = Database::new(&config.database)?;
    database.wait_until_reachable(DATABASE_ATTEMPTS).await?;
    Ok(database)
}

/// A pool for the tenant commands, once the database answers and has this release's schema: they do
/// not migrate, so a database that was never migrated is reported, not half-used.
async fn migrated_database(config: &std::path::Path) -> Result<Database, RunError> {
    let config = Config::load(config)?;
    let database = connect(&config).await?;
    let connection = database.get().await?;
    let found = schema_version(&*connection)
        .await
        .map_err(siphon_sbc_core::error::Error::from)?;
    drop(connection);
    let needed = latest_version();
    if found < needed {
        return Err(RunError::NotMigrated { found, needed });
    }
    Ok(database)
}

/// The result line of a status change: what happened, or that there was nothing to do.
fn describe(change: &StatusChange, now: &str) -> String {
    let word = if now == "active" {
        "activated"
    } else {
        "suspended"
    };
    if change.changed {
        format!(
            "{word} tenant {} ({})",
            change.tenant.slug, change.tenant.id
        )
    } else {
        format!(
            "tenant {} is already {now}; nothing changed",
            change.tenant.slug
        )
    }
}

async fn apply_migrations(database: &Database) -> Result<(), RunError> {
    let mut connection = database.get().await?;
    let report = migrate(&mut connection, MIGRATIONS).await?;
    tracing::info!(
        applied = ?report.applied,
        schema_version = report.schema_version,
        "database schema is current"
    );
    Ok(())
}

async fn serve(config: &Config) -> Result<(), RunError> {
    let database = connect(config).await?;
    apply_migrations(&database).await?;
    let address = config.http.listen;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|source| RunError::Listen { address, source })?;
    let registration =
        instances::register(&database, &config.node.id, RELEASE, latest_version()).await?;
    tracing::info!(
        %address,
        node = config.node.id.as_str(),
        instance = registration.id.as_str(),
        release = RELEASE,
        "serving"
    );
    let heartbeat = tokio::spawn(keep_registered(database.clone(), registration.clone()));
    let served = axum::serve(
        listener,
        router(AppState {
            database: database.clone(),
        }),
    )
    .with_graceful_shutdown(shutdown_requested())
    .await;
    heartbeat.abort();
    // Leaving the registry at once lets a rolling upgrade's migration proceed without waiting for
    // this instance's heartbeat to go stale. A failure here only delays that, so it is logged.
    if let Err(error) = instances::deregister(&database, &registration).await {
        tracing::error!(%error, instance = registration.id.as_str(), "cannot leave the instance registry");
    }
    served.map_err(RunError::Serve)
}

/// Refresh this instance's registry row until the task is aborted. A failed heartbeat is logged and
/// retried at the next tick: the row only goes stale after several are missed.
async fn keep_registered(database: Database, registration: Registration) {
    let mut ticker = tokio::time::interval(HEARTBEAT_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        if let Err(error) =
            instances::heartbeat(&database, &registration, RELEASE, latest_version()).await
        {
            tracing::warn!(%error, instance = registration.id.as_str(), "heartbeat failed");
        }
    }
}

/// Resolves on SIGTERM (the orchestrator stopping the pod) or SIGINT. If a handler cannot be
/// installed, that signal is logged and only the other one stops the server.
async fn shutdown_requested() {
    let interrupt = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "cannot listen for SIGINT");
            std::future::pending::<()>().await;
        }
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!(%error, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutdown requested; finishing requests in flight");
    // Give the Service a moment to stop sending new requests here before the listener closes.
    tokio::time::sleep(Duration::from_millis(500)).await;
}

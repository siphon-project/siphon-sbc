//! The one error type of the core crate. The API maps each variant to an HTTP status.

use std::path::PathBuf;

use crate::config::YamlError;
use crate::db::DatabaseSetupError;
use crate::migrate::MigrationError;

/// What went wrong in a core operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Postgres failed or could not be reached.
    #[error("database error: {0}")]
    Database(#[from] tokio_postgres::Error),
    /// The database configuration cannot be turned into a pool: a bad URL, an unreadable password or CA
    /// file, a CA file with no TLS to use it.
    #[error(transparent)]
    DatabaseSetup(#[from] DatabaseSetupError),
    /// Migrating stopped: a refusal by one of the rolling-upgrade gates, or a failure of the migration
    /// itself.
    #[error(transparent)]
    Migration(#[from] MigrationError),
    /// The pool was closed while a caller waited for a connection.
    #[error("the database pool is closed")]
    PoolClosed,
    /// Something stored could not be read back. Never the caller's fault.
    #[error("stored {what} could not be read: {reason}")]
    Corrupt { what: &'static str, reason: String },
    /// The configuration file could not be read.
    #[error("cannot read {path}: {source}")]
    ConfigRead {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The configuration file is not valid configuration; the error names the key.
    #[error("{path} is not valid configuration: {source}")]
    ConfigFile { path: PathBuf, source: YamlError },
    /// Configuration text is not valid configuration; the error names the key.
    #[error("not valid configuration: {0}")]
    ConfigParse(YamlError),
    /// Configuration that parsed but cannot be used.
    #[error("{0}")]
    ConfigInvalid(String),
}

/// A core result.
pub type Result<T> = std::result::Result<T, Error>;

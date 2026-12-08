//! A small Postgres connection pool: at most `pool_size` connections, idle ones reused.
//!
//! Hand-rolled on purpose. It is a semaphore over a list of clients; a pooling crate would add a
//! dependency for forty lines.
//!
//! # TLS
//!
//! A URL with `sslmode=require` connects over TLS ([`tls`]), and the server's certificate is verified
//! against the roots and the host connected to, as libpq's `verify-full` does: the roots are the file
//! `database.ca_file` names, or the compiled-in web roots. Any other mode connects in plaintext and never
//! asks the server for TLS, `prefer` included, so the mode in use is always the one the URL names and never
//! one a server's willingness decides. A CA file with no `sslmode=require` beside it is refused, since it
//! would never be used.
//!
//! # Failover
//!
//! The pool is written for a highly available Postgres: a primary and hot standbys, reached through a
//! host list with `target_session_attrs=read-write`, where a failover promotes a standby. A new
//! connection finds the primary by itself, because that is what the host list and the session attribute
//! do at connect time. What a failover leaves behind is the connections already made: to a primary that
//! is gone (they fail with a closed connection) or that is now a standby (it refuses every write with
//! SQLSTATE 25006, `read_only_sql_transaction`, and stays open, so nothing else would ever notice).
//!
//! So a [`Connection`] retries, once, on a fresh connection, where retrying cannot do a thing twice
//! ([`retries`] is the whole rule):
//!
//! - **25006** on any statement: the server refused it before it did anything, so nothing took effect.
//! - **A lost connection** on a statement that only reads ([`Work::of`]), or on the start of a
//!   transaction. A lost connection on a write is never retried: the write may have committed before the
//!   connection went, and doing it again is the one thing that must not happen.
//!
//! A transaction is begun `READ WRITE`, which a standby refuses at once (with SQLSTATE 0A000, not 25006:
//! [`classify_begin`]), so a connection to a demoted primary is found at the start of a transaction,
//! before any of its writes, and the transaction runs on the primary instead. A transaction that loses its connection part-way is not retried: only the code
//! that wrote it knows how to run it again.
//!
//! Every retry also retires every connection the pool made before it: once one connection has met a
//! failover, the others are to the same server. The connection a retry was refused on is never pooled
//! again.

pub mod tls;

use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_postgres::config::SslMode;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, NoTls, Row, SimpleQueryMessage, Transaction};

use crate::config::DatabaseConfig;
use crate::error::{Error, Result};

/// A configuration the pool cannot use.
#[derive(Debug, thiserror::Error)]
pub enum DatabaseSetupError {
    #[error("database.url is not a valid Postgres URL: {0}")]
    Url(tokio_postgres::Error),
    #[error("cannot read the database password from {path}: {source}")]
    PasswordFile {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error(transparent)]
    Roots(#[from] tls::RootsError),
    #[error(
        "a database CA file is set ({path}), but the database URL does not ask for sslmode=require, so it would never be used: add sslmode=require to the URL, or unset the CA file"
    )]
    CaFileWithoutTls { path: std::path::PathBuf },
}

/// How the pool's connections are made: in plaintext, or over TLS with the server verified.
#[derive(Clone)]
pub enum Connector {
    Plain,
    Tls(tls::MakeRustls),
}

impl Connector {
    /// The connector `postgres` asks for: TLS for `sslmode=require` and nothing else, verified against
    /// the certificates in `ca_file`, or the web roots without one. A CA file is read whenever it is set,
    /// so one that cannot be used stops startup, and is refused when nothing would use it.
    pub fn for_config(
        postgres: &tokio_postgres::Config,
        ca_file: Option<&Path>,
    ) -> std::result::Result<Self, DatabaseSetupError> {
        let roots = tls::roots(ca_file)?;
        if postgres.get_ssl_mode() != SslMode::Require {
            return match ca_file {
                Some(path) => Err(DatabaseSetupError::CaFileWithoutTls {
                    path: path.to_owned(),
                }),
                None => Ok(Connector::Plain),
            };
        }
        Ok(Connector::Tls(tls::MakeRustls::new(tls::client_config(
            roots,
        )?)))
    }

    /// Whether connections are made over TLS.
    pub fn is_tls(&self) -> bool {
        matches!(self, Connector::Tls(_))
    }
}

/// Why a statement failed, as far as retrying it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// SQLSTATE 25006: the server accepts no writes, so it refused the statement before doing anything.
    ReadOnly,
    /// The connection went, so whether the statement took effect is unknown.
    ConnectionLost,
    /// Anything else: the statement's own fault, which a second attempt would repeat.
    Other,
}

/// What a statement does, as far as retrying it after a lost connection goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// It only reads, so running it twice is the same as running it once.
    Read,
    /// It may write, or it is not recognisably a read.
    Write,
    /// The start of a transaction, which writes nothing until the transaction commits.
    Begin,
}

/// Which failure `error` is.
pub fn classify(error: &tokio_postgres::Error) -> Failure {
    let io = std::error::Error::source(error)
        .is_some_and(|source| source.downcast_ref::<std::io::Error>().is_some());
    classify_parts(error.code(), error.is_closed(), io)
}

/// Which failure `error` is, when it is the start of a `READ WRITE` transaction that failed. A standby
/// refuses that with SQLSTATE 0A000, `feature_not_supported` ("cannot set transaction read-write mode
/// during recovery"), not with 25006, so on a begin 0A000 means the same as 25006 does on a statement.
/// Measured against a real streaming standby, not read off the documentation.
pub fn classify_begin(error: &tokio_postgres::Error) -> Failure {
    let io = std::error::Error::source(error)
        .is_some_and(|source| source.downcast_ref::<std::io::Error>().is_some());
    classify_begin_parts(error.code(), error.is_closed(), io)
}

/// [`classify_begin`], from what an error says about itself.
pub fn classify_begin_parts(code: Option<&SqlState>, closed: bool, io: bool) -> Failure {
    if code == Some(&SqlState::FEATURE_NOT_SUPPORTED) {
        return Failure::ReadOnly;
    }
    classify_parts(code, closed, io)
}

/// [`classify`], from what an error says about itself: its SQLSTATE, whether the client found the
/// connection closed, and whether reading or writing the socket failed.
pub fn classify_parts(code: Option<&SqlState>, closed: bool, io: bool) -> Failure {
    if code == Some(&SqlState::READ_ONLY_SQL_TRANSACTION) {
        return Failure::ReadOnly;
    }
    // Class 08 is a connection exception; the 57P0x are the server going away under the connection: an
    // administrator's shutdown (what a failover does to the old primary), a crash, or a server still
    // starting.
    let lost = code.is_some_and(|code| {
        code.code().starts_with("08")
            || *code == SqlState::ADMIN_SHUTDOWN
            || *code == SqlState::CRASH_SHUTDOWN
            || *code == SqlState::CANNOT_CONNECT_NOW
    });
    if closed || io || lost {
        Failure::ConnectionLost
    } else {
        Failure::Other
    }
}

/// Whether a statement that failed with `failure` may run again on a fresh connection. Once, at most:
/// the caller never asks twice.
pub fn retries(failure: Failure, work: Work) -> bool {
    match failure {
        Failure::ReadOnly => true,
        Failure::ConnectionLost => matches!(work, Work::Read | Work::Begin),
        Failure::Other => false,
    }
}

/// The first word of a statement that only reads.
const READING: [&str; 5] = ["SELECT", "WITH", "SHOW", "VALUES", "TABLE"];

/// Words that make a statement more than a read wherever they appear: the data-modifying commands (a
/// `WITH` can hold one, and `SELECT ... FOR UPDATE` takes locks), `SELECT ... INTO`, which creates a
/// table, and the functions that change state. Every `pg_` function counts too, since several of them
/// lock, signal or end a backend.
const WRITING: [&str; 10] = [
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "INTO",
    "NEXTVAL",
    "SETVAL",
    "SET_CONFIG",
    "COPY",
    "CALL",
];

impl Work {
    /// What `sql` does. A read only when every statement in it starts with a reading word and no word
    /// in it writes; anything not recognisably a read is a write, so a mistake here costs a retry, never
    /// a second write. The words of string literals count too, which errs the same way.
    pub fn of(sql: &str) -> Self {
        let statements: Vec<&str> = sql
            .split(';')
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
            .collect();
        if statements.is_empty() {
            return Work::Write;
        }
        let words = |text: &str| -> Vec<String> {
            text.split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
                .filter(|word| !word.is_empty())
                .map(str::to_ascii_uppercase)
                .collect()
        };
        let reads = statements.iter().all(|statement| {
            let words = words(statement);
            words
                .first()
                .is_some_and(|first| READING.contains(&first.as_str()))
                && words
                    .iter()
                    .all(|word| !WRITING.contains(&word.as_str()) && !word.starts_with("PG_"))
        });
        if reads { Work::Read } else { Work::Write }
    }
}

/// The server the pool's connections are on, as that server sees itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Server {
    /// The address the connection reached, or `None` over a Unix socket.
    pub address: Option<String>,
    pub port: Option<i32>,
    /// Whether it is a standby. A pool reaching the primary through `target_session_attrs=read-write`
    /// reads false; true means its writes are being refused.
    pub in_recovery: bool,
}

/// A client the pool keeps, and the generation it was made in.
struct Pooled {
    client: Client,
    generation: u64,
}

struct Inner {
    config: tokio_postgres::Config,
    connector: Connector,
    idle: Mutex<Vec<Pooled>>,
    permits: Arc<Semaphore>,
    /// Raised by every retry: a client made before it is not pooled again.
    generation: AtomicU64,
}

impl Inner {
    async fn connect(&self) -> std::result::Result<Client, tokio_postgres::Error> {
        let client = match &self.connector {
            Connector::Plain => {
                let (client, connection) = self.config.connect(NoTls).await?;
                tokio::spawn(async move {
                    if let Err(error) = connection.await {
                        tracing::error!(%error, "postgres connection failed");
                    }
                });
                client
            }
            Connector::Tls(make) => {
                let (client, connection) = self.config.connect(make.clone()).await?;
                tokio::spawn(async move {
                    if let Err(error) = connection.await {
                        tracing::error!(%error, "postgres connection failed");
                    }
                });
                client
            }
        };
        // Every connection looks in siphon-sbc's own schema and nowhere else, so the SQL stays
        // unqualified and a table another application keeps in `public` is never reached by a name of
        // ours. Set here, on the connection, rather than as a startup option or a role setting: a managed
        // server's administrator may allow neither, and a pooler in front of it may reject the option.
        client
            .batch_execute(&format!("SET search_path = {}", crate::migrate::SCHEMA))
            .await?;
        Ok(client)
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// A failover was met: retire every client made so far, and return the generation the next ones
    /// belong to.
    fn retire_all(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        generation
    }
}

/// The pool. Cheap to clone; every clone shares the same connections.
#[derive(Clone)]
pub struct Database {
    inner: Arc<Inner>,
}

/// A connection borrowed from the pool, returned to it when dropped.
///
/// It answers the statement methods of [`Client`] itself, so that a statement a failover interrupts is
/// retried as the module documentation says; anything else reaches the client underneath, which is the
/// fresh one once a retry has made one.
pub struct Connection {
    client: Option<Client>,
    generation: u64,
    /// The client a retry made, which everything uses from then on.
    replacement: OnceLock<(Client, u64)>,
    /// Whether this connection has retried, so it never does a second time.
    retried: AtomicBool,
    /// Whether the client in use met a failover, or lost its connection, and nothing replaced it: it is
    /// not pooled again.
    failed: AtomicBool,
    inner: Arc<Inner>,
    _permit: OwnedSemaphorePermit,
}

impl Database {
    /// A pool for `config`. Nothing connects until the first [`Database::get`].
    pub fn new(config: &DatabaseConfig) -> std::result::Result<Self, DatabaseSetupError> {
        let mut postgres: tokio_postgres::Config =
            config.url.parse().map_err(DatabaseSetupError::Url)?;
        if let Some(path) = &config.password_file {
            let password = read_password(path)?;
            postgres.password(password);
        }
        Self::with_postgres_config(postgres, config.pool_size, config.ca_file.as_deref())
    }

    /// A pool over an already built Postgres configuration, its TLS chosen by [`Connector::for_config`].
    pub fn with_postgres_config(
        postgres: tokio_postgres::Config,
        pool_size: usize,
        ca_file: Option<&Path>,
    ) -> std::result::Result<Self, DatabaseSetupError> {
        let connector = Connector::for_config(&postgres, ca_file)?;
        Ok(Self::with_connector(postgres, pool_size, connector))
    }

    /// A pool over an already built Postgres configuration and connector.
    fn with_connector(
        mut postgres: tokio_postgres::Config,
        pool_size: usize,
        connector: Connector,
    ) -> Self {
        postgres.application_name("siphon-sbc");
        postgres.connect_timeout(Duration::from_secs(10));
        Self {
            inner: Arc::new(Inner {
                config: postgres,
                connector,
                idle: Mutex::new(Vec::new()),
                permits: Arc::new(Semaphore::new(pool_size)),
                generation: AtomicU64::new(0),
            }),
        }
    }

    /// Whether this pool's connections are made over TLS.
    pub fn uses_tls(&self) -> bool {
        self.inner.connector.is_tls()
    }

    /// Borrow a connection, waiting while all of them are in use.
    pub async fn get(&self) -> Result<Connection> {
        let permit = Arc::clone(&self.inner.permits)
            .acquire_owned()
            .await
            .map_err(|_| Error::PoolClosed)?;
        let (client, generation) = match self.take_idle() {
            Some(pooled) => (pooled.client, pooled.generation),
            None => {
                let generation = self.inner.generation();
                (self.inner.connect().await?, generation)
            }
        };
        Ok(Connection {
            client: Some(client),
            generation,
            replacement: OnceLock::new(),
            retried: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            inner: Arc::clone(&self.inner),
            _permit: permit,
        })
    }

    fn take_idle(&self) -> Option<Pooled> {
        let current = self.inner.generation();
        let mut idle = self
            .inner
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Some(pooled) = idle.pop() {
            if !pooled.client.is_closed() && pooled.generation == current {
                return Some(pooled);
            }
        }
        None
    }

    /// How many retries this pool has made: each one is a failover it met, or a connection it lost.
    pub fn retries(&self) -> u64 {
        self.inner.generation()
    }

    /// The server a connection from the pool is on now: where its writes go.
    pub async fn server(&self) -> Result<Server> {
        let connection = self.get().await?;
        let row = connection
            .query_one(
                "SELECT host(inet_server_addr()), inet_server_port(), pg_is_in_recovery()",
                &[],
            )
            .await?;
        Ok(Server {
            address: row.get(0),
            port: row.get(1),
            in_recovery: row.get(2),
        })
    }

    /// Wait until Postgres answers, retrying every two seconds up to `attempts` times. A pod can start
    /// before the database accepts connections (a primary restarting, a failover still promoting a
    /// standby); the database is usually a moment behind.
    pub async fn wait_until_reachable(&self, attempts: u32) -> Result<()> {
        let mut attempt = 1;
        loop {
            match self.get().await {
                Ok(connection) => {
                    connection.simple_query("SELECT 1").await?;
                    return Ok(());
                }
                Err(error) if attempt < attempts => {
                    tracing::warn!(%error, attempt, "database not reachable yet, retrying");
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// A password from a secrets file, without the line ending an editor leaves.
pub fn read_password(path: &std::path::Path) -> std::result::Result<String, DatabaseSetupError> {
    std::fs::read_to_string(path)
        .map(|password| password.trim_end_matches(['\r', '\n']).to_owned())
        .map_err(|source| DatabaseSetupError::PasswordFile {
            path: path.to_owned(),
            source,
        })
}

impl Connection {
    fn current(&self) -> &Client {
        match (self.replacement.get(), &self.client) {
            (Some((client, _)), _) | (None, Some(client)) => client,
            // Only `Drop` takes the client out.
            (None, None) => unreachable!("a connection's client is only taken when it is dropped"),
        }
    }

    /// After `error`, whether to run the statement again; when it is, the fresh client it runs on is in
    /// place. Gives `error` back when it is not to be retried, or this connection already has been, or no
    /// fresh connection can be made.
    async fn recover(
        &self,
        error: tokio_postgres::Error,
        work: Work,
    ) -> std::result::Result<(), tokio_postgres::Error> {
        let failure = classify(&error);
        if failure == Failure::Other {
            return Err(error);
        }
        if !retries(failure, work) || self.retried.swap(true, Ordering::SeqCst) {
            self.failed.store(true, Ordering::SeqCst);
            return Err(error);
        }
        let generation = self.inner.retire_all();
        match self.inner.connect().await {
            Ok(fresh) => {
                tracing::warn!(
                    %error,
                    ?failure,
                    ?work,
                    "a database statement failed in a way a failover causes; retrying it once on a fresh connection"
                );
                // Two statements of one connection racing here both retry on whichever client won.
                let _ = self.replacement.set((fresh, generation));
                Ok(())
            }
            Err(connect_error) => {
                self.failed.store(true, Ordering::SeqCst);
                tracing::error!(
                    %error,
                    %connect_error,
                    "a database statement failed in a way a failover causes, and no fresh connection could be made to retry it"
                );
                Err(error)
            }
        }
    }

    /// What a retried statement came to. A retry that fails as a failover would leaves a client nothing
    /// is to pool.
    fn settle<T>(
        &self,
        result: std::result::Result<T, tokio_postgres::Error>,
    ) -> std::result::Result<T, tokio_postgres::Error> {
        if let Err(error) = &result
            && classify(error) != Failure::Other
        {
            self.failed.store(true, Ordering::SeqCst);
        }
        result
    }

    /// [`Client::query`], retried as the module documentation says.
    pub async fn query(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> std::result::Result<Vec<Row>, tokio_postgres::Error> {
        match self.current().query(statement, params).await {
            Ok(rows) => Ok(rows),
            Err(error) => {
                self.recover(error, Work::of(statement)).await?;
                self.settle(self.current().query(statement, params).await)
            }
        }
    }

    /// [`Client::query_one`], retried as the module documentation says.
    pub async fn query_one(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> std::result::Result<Row, tokio_postgres::Error> {
        match self.current().query_one(statement, params).await {
            Ok(row) => Ok(row),
            Err(error) => {
                self.recover(error, Work::of(statement)).await?;
                self.settle(self.current().query_one(statement, params).await)
            }
        }
    }

    /// [`Client::query_opt`], retried as the module documentation says.
    pub async fn query_opt(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> std::result::Result<Option<Row>, tokio_postgres::Error> {
        match self.current().query_opt(statement, params).await {
            Ok(row) => Ok(row),
            Err(error) => {
                self.recover(error, Work::of(statement)).await?;
                self.settle(self.current().query_opt(statement, params).await)
            }
        }
    }

    /// [`Client::execute`], retried as the module documentation says.
    pub async fn execute(
        &self,
        statement: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> std::result::Result<u64, tokio_postgres::Error> {
        match self.current().execute(statement, params).await {
            Ok(count) => Ok(count),
            Err(error) => {
                self.recover(error, Work::of(statement)).await?;
                self.settle(self.current().execute(statement, params).await)
            }
        }
    }

    /// [`Client::batch_execute`], retried as the module documentation says.
    pub async fn batch_execute(
        &self,
        query: &str,
    ) -> std::result::Result<(), tokio_postgres::Error> {
        match self.current().batch_execute(query).await {
            Ok(()) => Ok(()),
            Err(error) => {
                self.recover(error, Work::of(query)).await?;
                self.settle(self.current().batch_execute(query).await)
            }
        }
    }

    /// [`Client::simple_query`], retried as the module documentation says.
    pub async fn simple_query(
        &self,
        query: &str,
    ) -> std::result::Result<Vec<SimpleQueryMessage>, tokio_postgres::Error> {
        match self.current().simple_query(query).await {
            Ok(messages) => Ok(messages),
            Err(error) => {
                self.recover(error, Work::of(query)).await?;
                self.settle(self.current().simple_query(query).await)
            }
        }
    }

    /// [`Client::transaction`], begun `READ WRITE` so a standby refuses it at once, and begun again on a
    /// fresh connection when a failover refuses or ends the first attempt.
    pub async fn transaction(
        &mut self,
    ) -> std::result::Result<Transaction<'_>, tokio_postgres::Error> {
        // From here on the client a retry made is the connection's own; the one it replaced goes.
        if let Some((fresh, generation)) = self.replacement.take() {
            self.client = Some(fresh);
            self.generation = generation;
        }
        let Self {
            client,
            replacement,
            retried,
            failed,
            inner,
            ..
        } = self;
        let Some(original) = client.as_mut() else {
            unreachable!("a connection's client is only taken when it is dropped")
        };
        let error = match original.build_transaction().read_only(false).start().await {
            Ok(transaction) => return Ok(transaction),
            Err(error) => error,
        };
        let failure = classify_begin(&error);
        if failure == Failure::Other {
            return Err(error);
        }
        if !retries(failure, Work::Begin) || retried.swap(true, Ordering::SeqCst) {
            failed.store(true, Ordering::SeqCst);
            return Err(error);
        }
        let generation = inner.retire_all();
        let fresh = match inner.connect().await {
            Ok(fresh) => fresh,
            Err(connect_error) => {
                failed.store(true, Ordering::SeqCst);
                tracing::error!(
                    %error,
                    %connect_error,
                    "a transaction could not begin in a way a failover causes, and no fresh connection could be made to begin it again"
                );
                return Err(error);
            }
        };
        tracing::warn!(
            %error,
            ?failure,
            "a transaction could not begin in a way a failover causes; beginning it again on a fresh connection"
        );
        let _ = replacement.set((fresh, generation));
        let Some((fresh, _)) = replacement.get_mut() else {
            return Err(error);
        };
        let begun = fresh.build_transaction().read_only(false).start().await;
        if let Err(error) = &begun
            && classify_begin(error) != Failure::Other
        {
            failed.store(true, Ordering::SeqCst);
        }
        begun
    }
}

impl Deref for Connection {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.current()
    }
}

impl DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut Client {
        if let Some((fresh, generation)) = self.replacement.take() {
            self.client = Some(fresh);
            self.generation = generation;
        }
        match &mut self.client {
            Some(client) => client,
            None => unreachable!("a connection's client is only taken when it is dropped"),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // A retry's client is the one to keep; the one it replaced met a failover and goes with this. A
        // client that met one and was not replaced goes too.
        let kept = if self.failed.load(Ordering::SeqCst) {
            None
        } else {
            match self.replacement.take() {
                Some(replacement) => Some(replacement),
                None => self.client.take().map(|client| (client, self.generation)),
            }
        };
        if let Some((client, generation)) = kept
            && !client.is_closed()
            && generation == self.inner.generation()
        {
            self.inner
                .idle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Pooled { client, generation });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio::io::AsyncReadExt;

    /// The code a startup message carries: protocol 3.0.
    const STARTUP: u32 = 196_608;
    /// The code of an SSLRequest.
    const SSL_REQUEST: u32 = 80_877_103;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/database-tls")
            .join(name)
    }

    fn postgres(url: &str) -> tokio_postgres::Config {
        url.parse().expect("a Postgres URL")
    }

    /// The code of the first message the pool sends a server: whether it asked for TLS or started in
    /// plaintext. The server answers nothing, so the connection itself fails.
    async fn first_message<S>(database: Database, accepted: S) -> u32
    where
        S: std::future::Future<Output = Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
    {
        let server = async move {
            let header = tokio::time::timeout(Duration::from_secs(5), async move {
                let mut stream = accepted.await;
                let mut header = [0u8; 8];
                stream.read_exact(&mut header).await.expect("a message");
                header
            })
            .await
            .expect("the pool reached the server");
            u32::from_be_bytes([header[4], header[5], header[6], header[7]])
        };
        let client = async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), database.get()).await;
        };
        let (code, ()) = tokio::join!(server, client);
        code
    }

    /// `query` is the URL's query string; the server is a listener on a port of its own.
    async fn first_message_over_tcp(query: &str) -> u32 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("address").port();
        let database = Database::with_postgres_config(
            postgres(&format!(
                "postgresql://siphon_sbc:secret@127.0.0.1:{port}/siphon_sbc{query}"
            )),
            1,
            None,
        )
        .expect("pool");
        first_message(database, async move {
            let (stream, _) = listener.accept().await.expect("accept");
            Box::new(stream) as Box<dyn tokio::io::AsyncRead + Unpin + Send>
        })
        .await
    }

    #[test]
    fn only_sslmode_require_connects_over_tls() {
        for (url, tls) in [
            ("postgresql://siphon_sbc@db.example.com/siphon_sbc", false),
            (
                "postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=disable",
                false,
            ),
            (
                "postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=prefer",
                false,
            ),
            (
                "postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=require",
                true,
            ),
        ] {
            let database = Database::with_postgres_config(postgres(url), 1, None).expect("pool");
            assert_eq!(database.uses_tls(), tls, "{url}");
        }
    }

    #[tokio::test]
    async fn only_sslmode_require_asks_the_server_for_tls() {
        assert_eq!(
            first_message_over_tcp("?sslmode=require").await,
            SSL_REQUEST
        );
        // Positive control above; prefer, the default, never asks.
        assert_eq!(first_message_over_tcp("?sslmode=prefer").await, STARTUP);
        assert_eq!(first_message_over_tcp("?sslmode=disable").await, STARTUP);
        assert_eq!(first_message_over_tcp("").await, STARTUP);
    }

    #[tokio::test]
    async fn a_unix_socket_with_sslmode_disable_starts_in_plaintext() {
        let directory = std::env::temp_dir().join(format!(
            "siphon-sbc-socket-{}",
            crate::random::random_hex(6).expect("random")
        ));
        std::fs::create_dir_all(&directory).expect("directory");
        let listener =
            tokio::net::UnixListener::bind(directory.join(".s.PGSQL.5432")).expect("bind");
        let mut config = tokio_postgres::Config::new();
        config
            .host_path(&directory)
            .port(5432)
            .user("siphon_sbc")
            .dbname("siphon_sbc")
            .ssl_mode(SslMode::Disable);
        let database = Database::with_postgres_config(config, 1, None).expect("pool");
        assert!(!database.uses_tls());
        let code = first_message(database, async move {
            let (stream, _) = listener.accept().await.expect("accept");
            Box::new(stream) as Box<dyn tokio::io::AsyncRead + Unpin + Send>
        })
        .await;
        std::fs::remove_dir_all(&directory).expect("clean up");
        assert_eq!(code, STARTUP);
    }

    #[test]
    fn a_ca_file_without_sslmode_require_is_refused() {
        let bundle = fixture("ca-bundle.crt");
        for url in [
            "postgresql://siphon_sbc@db.example.com/siphon_sbc",
            "postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=prefer",
            "postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=disable",
        ] {
            assert!(
                matches!(
                    Database::with_postgres_config(postgres(url), 1, Some(&bundle)),
                    Err(DatabaseSetupError::CaFileWithoutTls { .. })
                ),
                "{url}"
            );
        }
        // Positive control: the same file with sslmode=require is used.
        let database = Database::with_postgres_config(
            postgres("postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=require"),
            1,
            Some(&bundle),
        )
        .expect("pool");
        assert!(database.uses_tls());
    }

    #[test]
    fn a_ca_file_that_cannot_be_used_stops_startup() {
        let url = postgres("postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=require");
        let missing = fixture("no-such-file.crt");
        let error = Database::with_postgres_config(url.clone(), 1, Some(&missing))
            .err()
            .expect("refused");
        assert!(
            matches!(
                error,
                DatabaseSetupError::Roots(tls::RootsError::Unreadable { .. })
            ),
            "{error}"
        );
        assert!(error.to_string().contains("no-such-file.crt"), "{error}");
        // A file with no certificate in it: the generator script.
        let error = Database::with_postgres_config(url, 1, Some(&fixture("generate.sh")))
            .err()
            .expect("refused");
        assert!(
            matches!(
                error,
                DatabaseSetupError::Roots(tls::RootsError::Empty { .. })
            ),
            "{error}"
        );
    }

    #[test]
    fn database_new_reads_the_ca_file_from_the_configuration() {
        let config = DatabaseConfig {
            url: "postgresql://siphon_sbc@db.example.com/siphon_sbc?sslmode=require".to_owned(),
            ca_file: Some(fixture("no-such-file.crt")),
            ..DatabaseConfig::default()
        };
        assert!(matches!(
            Database::new(&config),
            Err(DatabaseSetupError::Roots(_))
        ));
        let config = DatabaseConfig {
            ca_file: Some(fixture("ca-bundle.crt")),
            ..config
        };
        assert!(Database::new(&config).expect("pool").uses_tls());
    }

    #[test]
    fn a_password_file_loses_its_line_ending_and_nothing_else() {
        let directory = std::env::temp_dir().join(format!(
            "siphon-sbc-password-{}",
            crate::random::random_hex(6).expect("random")
        ));
        std::fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("password");
        for (written, read) in [
            ("secret\n", "secret"),
            ("secret\r\n", "secret"),
            ("secret", "secret"),
            // Only the line ending: a space is part of a password.
            ("sec ret \n", "sec ret "),
        ] {
            std::fs::write(&path, written).expect("write");
            assert_eq!(read_password(&path).expect("read"), read, "{written:?}");
        }
        let missing = directory.join("missing");
        let error = read_password(&missing).expect_err("missing");
        assert!(
            matches!(&error, DatabaseSetupError::PasswordFile { path, .. } if *path == missing),
            "{error}"
        );
        std::fs::remove_dir_all(&directory).expect("clean up");
    }

    #[test]
    fn the_password_file_is_the_password_the_pool_connects_with() {
        let directory = std::env::temp_dir().join(format!(
            "siphon-sbc-password-pool-{}",
            crate::random::random_hex(6).expect("random")
        ));
        std::fs::create_dir_all(&directory).expect("directory");
        let path = directory.join("password");
        std::fs::write(&path, "from-the-file\n").expect("write");
        let config = DatabaseConfig {
            password_file: Some(path.clone()),
            ..DatabaseConfig::default()
        };
        assert!(Database::new(&config).is_ok());
        // The positive control above; a file that is not there stops startup.
        let config = DatabaseConfig {
            password_file: Some(directory.join("missing")),
            ..DatabaseConfig::default()
        };
        assert!(matches!(
            Database::new(&config),
            Err(DatabaseSetupError::PasswordFile { .. })
        ));
        // A URL that is not a Postgres URL stops startup too.
        let config = DatabaseConfig {
            url: "not a url".to_owned(),
            ..DatabaseConfig::default()
        };
        assert!(matches!(
            Database::new(&config),
            Err(DatabaseSetupError::Url(_))
        ));
        std::fs::remove_dir_all(&directory).expect("clean up");
    }

    #[test]
    fn a_read_only_server_is_retried_for_every_kind_of_work() {
        let failure = classify_parts(Some(&SqlState::READ_ONLY_SQL_TRANSACTION), false, false);
        assert_eq!(failure, Failure::ReadOnly);
        for work in [Work::Read, Work::Write, Work::Begin] {
            assert!(retries(failure, work), "{work:?}");
        }
    }

    #[test]
    fn a_lost_connection_is_retried_for_a_read_and_a_begin_but_never_a_write() {
        let lost = [
            classify_parts(None, true, false),
            classify_parts(None, false, true),
            classify_parts(Some(&SqlState::CONNECTION_FAILURE), false, false),
            classify_parts(Some(&SqlState::CONNECTION_EXCEPTION), false, false),
            classify_parts(Some(&SqlState::ADMIN_SHUTDOWN), false, false),
            classify_parts(Some(&SqlState::CRASH_SHUTDOWN), false, false),
            classify_parts(Some(&SqlState::CANNOT_CONNECT_NOW), false, false),
        ];
        for failure in lost {
            assert_eq!(failure, Failure::ConnectionLost);
            assert!(retries(failure, Work::Read));
            assert!(retries(failure, Work::Begin));
            assert!(
                !retries(failure, Work::Write),
                "a write that lost its connection may have committed"
            );
        }
    }

    #[test]
    fn a_standby_refusing_to_begin_read_write_is_retried_but_the_same_code_on_a_statement_is_not() {
        let refused = classify_begin_parts(Some(&SqlState::FEATURE_NOT_SUPPORTED), false, false);
        assert_eq!(refused, Failure::ReadOnly);
        assert!(retries(refused, Work::Begin));
        // Anywhere but a begin it is the statement's own fault.
        assert_eq!(
            classify_parts(Some(&SqlState::FEATURE_NOT_SUPPORTED), false, false),
            Failure::Other
        );
        // A begin classifies everything else as a statement does.
        assert_eq!(
            classify_begin_parts(Some(&SqlState::READ_ONLY_SQL_TRANSACTION), false, false),
            Failure::ReadOnly
        );
        assert_eq!(
            classify_begin_parts(None, true, false),
            Failure::ConnectionLost
        );
        assert_eq!(
            classify_begin_parts(Some(&SqlState::UNIQUE_VIOLATION), false, false),
            Failure::Other
        );
    }

    #[test]
    fn any_other_failure_is_never_retried() {
        for code in [
            SqlState::UNIQUE_VIOLATION,
            SqlState::SYNTAX_ERROR,
            SqlState::INSUFFICIENT_PRIVILEGE,
            SqlState::T_R_SERIALIZATION_FAILURE,
            SqlState::QUERY_CANCELED,
        ] {
            let failure = classify_parts(Some(&code), false, false);
            assert_eq!(failure, Failure::Other, "{code:?}");
            for work in [Work::Read, Work::Write, Work::Begin] {
                assert!(!retries(failure, work), "{code:?} {work:?}");
            }
        }
        assert_eq!(classify_parts(None, false, false), Failure::Other);
    }

    #[test]
    fn only_a_recognisable_read_counts_as_one() {
        for read in [
            "SELECT 1",
            "  select id, name FROM tenants WHERE id = $1",
            "WITH recent AS (SELECT * FROM calls) SELECT count(*) FROM recent",
            "SHOW transaction_read_only",
            "VALUES (1)",
            "SELECT 1; SELECT 2;",
        ] {
            assert_eq!(Work::of(read), Work::Read, "{read}");
        }
        for write in [
            "INSERT INTO tenants (name) VALUES ($1)",
            "UPDATE tenants SET name = $1",
            "DELETE FROM calls",
            "WITH gone AS (DELETE FROM calls RETURNING id) SELECT count(*) FROM gone",
            "SELECT id FROM queue_entries FOR UPDATE SKIP LOCKED",
            "SELECT * INTO copy_of_calls FROM calls",
            "SELECT nextval('calls_id_seq')",
            "SELECT pg_advisory_lock(1)",
            "SELECT pg_terminate_backend(42)",
            "SELECT set_config('x', 'y', false)",
            "SELECT 1; CREATE TABLE t (id int)",
            "CREATE TABLE t (id int)",
            "DO $$ BEGIN END $$",
            "BEGIN",
            "",
            "  ;  ",
        ] {
            assert_eq!(Work::of(write), Work::Write, "{write}");
        }
    }
}

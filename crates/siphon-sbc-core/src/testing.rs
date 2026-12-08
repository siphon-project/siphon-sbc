//! Support for integration tests against a real Postgres: each test gets a fresh, migrated
//! database of its own and drops it when done.
//!
//! Compiled only with the `postgres-tests` feature. The server is found through
//! `SIPHON_SBC_TEST_DATABASE_URL`, a URL for a role allowed to create databases.

use ring::digest;

use crate::db::Database;
use crate::migrate::{MIGRATIONS, Migration, migrate};
pub use crate::random::random_hex;

/// The variable naming the test server.
pub const TEST_DATABASE_URL: &str = "SIPHON_SBC_TEST_DATABASE_URL";

/// A database created for one test.
pub struct TestDatabase {
    pub database: Database,
    name: String,
    server: tokio_postgres::Config,
}

async fn connect(config: &tokio_postgres::Config) -> Result<tokio_postgres::Client, String> {
    let (client, connection) = config
        .connect(tokio_postgres::NoTls)
        .await
        .map_err(|error| format!("cannot reach the test Postgres: {error}"))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// Every template database's name starts with this, so stale ones can be found and dropped.
const TEMPLATE_PREFIX: &str = "siphon_sbc_template_";

/// The scratch name a template is built under before it is renamed to its digest name.
const TEMPLATE_BUILDING: &str = "siphon_sbc_template_building";

/// The advisory lock that guards the template. Clones hold it shared (many at once), a build or a
/// stale-template drop holds it exclusively, so nothing is dropped while another process clones it.
const TEMPLATE_LOCK: i64 = 0x7369_7062_7363_7470;

/// The name of the template database for `migrations`: a digest over every migration's version, name,
/// compatibility and SQL text, so a changed migration never reuses a template built from the old one.
pub fn template_name(migrations: &[Migration]) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    for migration in migrations {
        context.update(&migration.version.to_be_bytes());
        context.update(&migration.compatible_from.to_be_bytes());
        // Length-prefixed, so moving a byte from the name into the SQL changes the digest.
        context.update(&(migration.name.len() as u64).to_be_bytes());
        context.update(migration.name.as_bytes());
        context.update(&(migration.sql.len() as u64).to_be_bytes());
        context.update(migration.sql.as_bytes());
    }
    let mut name = String::from(TEMPLATE_PREFIX);
    for byte in context.finish().as_ref().iter().take(8) {
        name.push_str(&format!("{byte:02x}"));
    }
    name
}

/// The test server's configuration, from `SIPHON_SBC_TEST_DATABASE_URL`: the server itself, whatever
/// database the URL names.
pub fn server_config() -> Result<tokio_postgres::Config, String> {
    let url = std::env::var(TEST_DATABASE_URL).map_err(|_| {
        format!("{TEST_DATABASE_URL} must name a Postgres server for the postgres-tests feature")
    })?;
    url.parse()
        .map_err(|error| format!("{TEST_DATABASE_URL} is not a Postgres URL: {error}"))
}

async fn database_exists(client: &tokio_postgres::Client, name: &str) -> Result<bool, String> {
    client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)",
            &[&name],
        )
        .await
        .map(|row| row.get(0))
        .map_err(|error| format!("cannot look for {name}: {error}"))
}

/// Build the template for `migrations`, called with the lock held exclusively: drop every other template
/// (stale digests and a half-built leftover), migrate a scratch database, and rename it once nothing is
/// connected to it, because `CREATE DATABASE ... TEMPLATE` refuses a source that has sessions.
async fn build_template(
    server: &tokio_postgres::Config,
    client: &tokio_postgres::Client,
    migrations: &[Migration],
) -> Result<(), String> {
    let template = template_name(migrations);
    if database_exists(client, &template).await? {
        return Ok(());
    }
    let stale = client
        .query(
            "SELECT datname FROM pg_database WHERE datname LIKE $1",
            &[&format!("{}%", TEMPLATE_PREFIX.replace('_', "\\_"))],
        )
        .await
        .map_err(|error| format!("cannot list templates: {error}"))?;
    for row in stale {
        let old: String = row.get(0);
        client
            .batch_execute(&format!("DROP DATABASE IF EXISTS {old} WITH (FORCE)"))
            .await
            .map_err(|error| format!("cannot drop {old}: {error}"))?;
    }
    client
        .batch_execute(&format!("CREATE DATABASE {TEMPLATE_BUILDING}"))
        .await
        .map_err(|error| format!("cannot create {TEMPLATE_BUILDING}: {error}"))?;
    let mut config = server.clone();
    config.dbname(TEMPLATE_BUILDING);
    let mut connection = connect(&config).await?;
    migrate(&mut connection, migrations)
        .await
        .map_err(|error| error.to_string())?;
    drop(connection);
    // The session ends when its connection task sees the close; wait for the server to agree.
    for _ in 0..200 {
        let sessions: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1",
                &[&TEMPLATE_BUILDING],
            )
            .await
            .map_err(|error| format!("cannot count sessions: {error}"))?
            .get(0);
        if sessions == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    client
        .batch_execute(&format!(
            "ALTER DATABASE {TEMPLATE_BUILDING} RENAME TO {template}"
        ))
        .await
        .map_err(|error| format!("cannot rename the template to {template}: {error}"))
}

/// Create database `name` as a copy of the template for `migrations`, building the template first when
/// this server has none. Safe to call from many tests and many test binaries at once.
async fn clone_template(
    server: &tokio_postgres::Config,
    name: &str,
    migrations: &[Migration],
) -> Result<(), String> {
    let template = template_name(migrations);
    let client = connect(server).await?;
    // Another process may drop this template between building it and cloning it (a different digest
    // being built there), so look again rather than trust one build.
    for _ in 0..5 {
        client
            .execute("SELECT pg_advisory_lock_shared($1)", &[&TEMPLATE_LOCK])
            .await
            .map_err(|error| format!("cannot take the template lock: {error}"))?;
        if database_exists(&client, &template).await? {
            let created = client
                .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE {template}"))
                .await
                .map_err(|error| format!("cannot create {name} from {template}: {error}"));
            client
                .execute("SELECT pg_advisory_unlock_shared($1)", &[&TEMPLATE_LOCK])
                .await
                .map_err(|error| format!("cannot release the template lock: {error}"))?;
            return created;
        }
        client
            .execute("SELECT pg_advisory_unlock_shared($1)", &[&TEMPLATE_LOCK])
            .await
            .map_err(|error| format!("cannot release the template lock: {error}"))?;
        client
            .execute("SELECT pg_advisory_lock($1)", &[&TEMPLATE_LOCK])
            .await
            .map_err(|error| format!("cannot take the template lock: {error}"))?;
        let built = build_template(server, &client, migrations).await;
        client
            .execute("SELECT pg_advisory_unlock($1)", &[&TEMPLATE_LOCK])
            .await
            .map_err(|error| format!("cannot release the template lock: {error}"))?;
        built?;
    }
    Err(format!("the template {template} keeps disappearing"))
}

impl TestDatabase {
    async fn from_name(server: tokio_postgres::Config, name: String) -> Result<Self, String> {
        let mut config = server.clone();
        config.dbname(&name);
        Ok(Self {
            database: Database::with_postgres_config(config, 8, None)
                .map_err(|error| error.to_string())?,
            name,
            server,
        })
    }

    fn fresh_name() -> Result<String, String> {
        Ok(format!(
            "siphon_sbc_test_{}",
            random_hex(6).map_err(|error| error.to_string())?
        ))
    }

    /// Create an empty database, without running migrations.
    pub async fn empty() -> Result<Self, String> {
        let server = server_config()?;
        let name = Self::fresh_name()?;
        connect(&server)
            .await?
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .map_err(|error| format!("cannot create {name}: {error}"))?;
        Self::from_name(server, name).await
    }

    /// Create a database with this release's migrations applied: a copy of a template database that is
    /// migrated once per migration list and server, not a migration run per test.
    pub async fn migrated() -> Result<Self, String> {
        let server = server_config()?;
        let name = Self::fresh_name()?;
        clone_template(&server, &name, MIGRATIONS).await?;
        Self::from_name(server, name).await
    }

    /// The name of this database on the server.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Drop the database. Connections still open are terminated first.
    pub async fn finish(self) -> Result<(), String> {
        let Self {
            database,
            name,
            server,
        } = self;
        drop(database);
        connect(&server)
            .await?
            .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .await
            .map_err(|error| format!("cannot drop {name}: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration(name: &'static str, sql: &'static str) -> Migration {
        Migration {
            version: 1,
            name,
            compatible_from: 1,
            sql,
        }
    }

    #[test]
    fn a_template_is_named_for_exactly_the_migrations_it_was_built_from() {
        let base = template_name(&[migration("a", "SELECT 1")]);
        assert!(base.starts_with(TEMPLATE_PREFIX), "{base}");
        // Positive control: the same list names the same template.
        assert_eq!(template_name(&[migration("a", "SELECT 1")]), base);
        // A changed SQL text, name, compatibility or length each names another.
        assert_ne!(template_name(&[migration("a", "SELECT 2")]), base);
        assert_ne!(template_name(&[migration("b", "SELECT 1")]), base);
        assert_ne!(
            template_name(&[Migration {
                compatible_from: 0,
                ..migration("a", "SELECT 1")
            }]),
            base
        );
        assert_ne!(template_name(&[]), base);
        // A byte moved from the name into the SQL is a different list.
        assert_ne!(
            template_name(&[migration("ab", "c")]),
            template_name(&[migration("a", "bc")])
        );
    }

    #[test]
    fn the_shipped_list_has_a_template_of_its_own() {
        assert_ne!(template_name(MIGRATIONS), template_name(&[]));
        assert!(
            template_name(MIGRATIONS).len() < 64,
            "a Postgres identifier"
        );
    }
}

//! Schema migrations, written for rolling upgrades.
//!
//! A rolling upgrade runs the old and the new release side by side against one database until the
//! old one has finished its work. So a migration is either:
//!
//! - **expanding**: it only adds (a table, a nullable column, an index), and the releases before it
//!   keep working. Its `compatible_from` stays at the previous migration's value.
//! - **contracting**: it removes or changes something an older release still uses. Its
//!   `compatible_from` is raised to the first schema version whose release no longer needs it.
//!
//! Two gates follow from that, both enforced here rather than left to the operator:
//!
//! - a release refuses to start against a database migrated past what it can run with: an applied
//!   migration it does not know has `compatible_from` above its own latest version;
//! - a release does not apply a migration while a running instance of an older release would break
//!   under it (see [`crate::instances`]); it reports which instances are in the way instead.
//!
//! Migrations are numbered SQL files embedded in the binary. They run one at a time, each in its own
//! transaction, under an advisory lock so two instances starting together do not race.
//!
//! # Where everything lives
//!
//! Every table, view and sequence of siphon-sbc is in the schema [`SCHEMA`], the bookkeeping table
//! `schema_migrations` included, from the first migration. The runner always names the bookkeeping
//! table with its schema, since another application sharing the server may well keep a
//! `schema_migrations` of its own in `public`. Migrations run with [`SCHEMA`] as the search path, so
//! what they create lands there and their SQL stays unqualified.

use std::time::Duration;

use tokio_postgres::{Client, GenericClient};

use crate::instances::is_live;

/// One schema change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    /// The oldest schema version whose release still runs correctly once this migration is applied.
    pub compatible_from: i32,
    pub sql: &'static str,
}

/// This release's migrations, oldest first.
pub const MIGRATIONS: &[Migration] = &[
    // The first migration: it only adds the instance registry the two gates above read.
    Migration {
        version: 1,
        name: "instances",
        compatible_from: 1,
        sql: include_str!("../migrations/0001_instances.sql"),
    },
    // Both of the next two only add, so a release from before them keeps working: `compatible_from`
    // stays at 1 until a migration removes or changes something an older release still uses.
    Migration {
        version: 2,
        name: "tenancy",
        compatible_from: 1,
        sql: include_str!("../migrations/0002_tenancy.sql"),
    },
    Migration {
        version: 3,
        name: "audit_log",
        compatible_from: 1,
        sql: include_str!("../migrations/0003_audit_log.sql"),
    },
];

/// The Postgres schema every table, view and sequence of siphon-sbc is in. Connections have it as their
/// search path ([`crate::db`]), and the SQL elsewhere names nothing in it by schema.
pub const SCHEMA: &str = "siphon_sbc";

/// The schema version this release is written against.
pub fn latest_version() -> i32 {
    MIGRATIONS.last().map_or(0, |migration| migration.version)
}

/// The newest schema version applied to the database behind `client`, or 0 when no release has migrated
/// it. It only reads, for a command that has to find the schema it was written for rather than migrate.
pub async fn schema_version(client: &impl GenericClient) -> Result<i32, tokio_postgres::Error> {
    let migrated: bool = client
        .query_one(
            &format!("SELECT to_regclass('{SCHEMA}.schema_migrations') IS NOT NULL"),
            &[],
        )
        .await?
        .get(0);
    if !migrated {
        return Ok(0);
    }
    Ok(client
        .query_one(
            &format!("SELECT coalesce(max(version), 0) FROM {SCHEMA}.schema_migrations"),
            &[],
        )
        .await?
        .get(0))
}

/// Serialises migrations between processes: the ASCII of `SIPHONSB`. An arbitrary constant; it only has
/// to be the same in every release, and to differ from the lock any other application sharing the server
/// takes.
const MIGRATION_LOCK: i64 = 0x5349_5048_4f4e_5342;

/// How recently an instance must have been seen to count as running.
pub const INSTANCE_LIVENESS: Duration = Duration::from_secs(30);

/// Why migrating stopped.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
    #[error(
        "the database is at schema {applied}, migrated by a newer release that needs at least schema {needs}; this release only knows schema {known}, so it cannot run against it"
    )]
    TooNew {
        applied: i32,
        needs: i32,
        known: i32,
    },
    #[error(
        "migration {version} is recorded as {recorded:?} in the database but this release calls it {expected:?}; the database was migrated by a different build"
    )]
    Diverged {
        version: i32,
        recorded: String,
        expected: &'static str,
    },
    #[error(
        "migration {version} ({name}) would break {instances} running on schema {oldest}; it needs schema {needs} or newer. Let the older release drain and stop, then start this one again"
    )]
    OlderInstancesRunning {
        version: i32,
        name: &'static str,
        instances: String,
        oldest: i32,
        needs: i32,
    },
    #[error("the migration list is malformed: {0}")]
    Malformed(String),
}

/// What [`migrate`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// The versions this call applied.
    pub applied: Vec<i32>,
    /// The highest version in the database afterwards.
    pub schema_version: i32,
}

fn check_list(migrations: &[Migration]) -> Result<(), MigrationError> {
    let mut previous: Option<&Migration> = None;
    for migration in migrations {
        if migration.compatible_from > migration.version || migration.compatible_from < 1 {
            return Err(MigrationError::Malformed(format!(
                "migration {} has compatible_from {}",
                migration.version, migration.compatible_from
            )));
        }
        match previous {
            Some(previous) => {
                if migration.version != previous.version + 1 {
                    return Err(MigrationError::Malformed(format!(
                        "migration {} follows {}; versions must count up by one",
                        migration.version, previous.version
                    )));
                }
                if migration.compatible_from < previous.compatible_from {
                    return Err(MigrationError::Malformed(format!(
                        "migration {} lowers compatible_from below migration {}'s",
                        migration.version, previous.version
                    )));
                }
            }
            // The first migration is version 1: the bookkeeping counts from there, and a list that
            // started anywhere else would never apply its first entry's predecessors.
            None if migration.version != 1 => {
                return Err(MigrationError::Malformed(format!(
                    "the first migration is {}; versions start at 1",
                    migration.version
                )));
            }
            None => {}
        }
        previous = Some(migration);
    }
    Ok(())
}

/// Bring the database up to `migrations`, refusing when that would break a running instance or
/// when the database is ahead of what this release can run with.
pub async fn migrate(
    client: &mut Client,
    migrations: &[Migration],
) -> Result<MigrationReport, MigrationError> {
    check_list(migrations)?;
    let known = migrations.last().map_or(0, |migration| migration.version);
    let mut applied_now = Vec::new();
    loop {
        let transaction = client.transaction().await?;
        transaction
            .execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
            .await?;
        // Made here, in the transaction that holds the lock, so two instances starting together on an
        // empty database cannot both try to create it. The search path is set for the transaction only,
        // so it cannot leak into what the connection does next.
        transaction
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {SCHEMA};
                 CREATE TABLE IF NOT EXISTS {SCHEMA}.schema_migrations (
                     version integer PRIMARY KEY,
                     name text NOT NULL,
                     compatible_from integer NOT NULL,
                     applied_at timestamptz NOT NULL DEFAULT now()
                 );
                 SET LOCAL search_path = {SCHEMA}"
            ))
            .await?;
        let rows = transaction
            .query(
                &format!(
                    "SELECT version, name, compatible_from FROM {SCHEMA}.schema_migrations ORDER BY version"
                ),
                &[],
            )
            .await?;
        let mut schema_version = 0;
        for row in &rows {
            let version: i32 = row.get(0);
            let name: String = row.get(1);
            let compatible_from: i32 = row.get(2);
            schema_version = schema_version.max(version);
            match migrations
                .iter()
                .find(|migration| migration.version == version)
            {
                Some(migration) if migration.name != name => {
                    return Err(MigrationError::Diverged {
                        version,
                        recorded: name,
                        expected: migration.name,
                    });
                }
                Some(_) => {}
                None if compatible_from > known => {
                    return Err(MigrationError::TooNew {
                        applied: version,
                        needs: compatible_from,
                        known,
                    });
                }
                None => {}
            }
        }
        let Some(next) = migrations
            .iter()
            .find(|migration| migration.version > schema_version)
        else {
            transaction.commit().await?;
            return Ok(MigrationReport {
                applied: applied_now,
                schema_version,
            });
        };
        refuse_if_older_instances_would_break(&transaction, next).await?;
        transaction.batch_execute(next.sql).await?;
        transaction
            .execute(
                &format!(
                    "INSERT INTO {SCHEMA}.schema_migrations (version, name, compatible_from) VALUES ($1, $2, $3)"
                ),
                &[&next.version, &next.name, &next.compatible_from],
            )
            .await?;
        transaction.commit().await?;
        tracing::info!(
            version = next.version,
            name = next.name,
            "applied database migration"
        );
        applied_now.push(next.version);
    }
}

/// Refuse `migration` while an instance that is running would break under it: one whose schema is
/// older than the migration's `compatible_from`. Before the registry exists (the first migration
/// makes it) nothing can be running, so there is nothing to refuse.
async fn refuse_if_older_instances_would_break(
    transaction: &tokio_postgres::Transaction<'_>,
    migration: &Migration,
) -> Result<(), MigrationError> {
    let registry_exists: bool = transaction
        .query_one(
            &format!("SELECT to_regclass('{SCHEMA}.instances') IS NOT NULL"),
            &[],
        )
        .await?
        .get(0);
    if !registry_exists {
        return Ok(());
    }
    let rows = transaction
        .query(
            &format!(
                "SELECT release, schema_version FROM instances
                 WHERE {} AND schema_version < $1
                 ORDER BY schema_version",
                is_live("instances")
            ),
            &[&migration.compatible_from],
        )
        .await?;
    let Some(oldest) = rows.first().map(|row| row.get::<_, i32>(1)) else {
        return Ok(());
    };
    let instances = rows
        .iter()
        .map(|row| {
            let release: String = row.get(0);
            let schema: i32 = row.get(1);
            format!("release {release} (schema {schema})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(MigrationError::OlderInstancesRunning {
        version: migration.version,
        name: migration.name,
        instances,
        oldest,
        needs: migration.compatible_from,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration(version: i32, compatible_from: i32) -> Migration {
        Migration {
            version,
            name: "m",
            compatible_from,
            sql: "",
        }
    }

    #[test]
    fn the_shipped_list_is_well_formed() {
        check_list(MIGRATIONS).expect("well formed");
        assert_eq!(
            latest_version(),
            i32::try_from(MIGRATIONS.len()).expect("fits")
        );
        let names: Vec<&str> = MIGRATIONS.iter().map(|migration| migration.name).collect();
        assert_eq!(names, ["instances", "tenancy", "audit_log"]);
        assert!(MIGRATIONS[0].sql.contains("CREATE TABLE instances"));
        assert!(MIGRATIONS[1].sql.contains("CREATE TABLE tenants"));
        assert!(MIGRATIONS[2].sql.contains("CREATE TABLE audit_log"));
        // Each of the three only adds, so a release from before any of them still runs.
        assert!(
            MIGRATIONS
                .iter()
                .all(|migration| migration.compatible_from == 1)
        );
    }

    #[test]
    fn versions_count_up_by_one_and_compatibility_never_goes_back() {
        assert!(check_list(&[migration(1, 1), migration(3, 1)]).is_err());
        assert!(check_list(&[migration(1, 1), migration(2, 3)]).is_err());
        assert!(check_list(&[migration(1, 1), migration(2, 2), migration(3, 1)]).is_err());
        check_list(&[migration(1, 1), migration(2, 1), migration(3, 2)]).expect("valid");
    }

    #[test]
    fn the_list_starts_at_one_and_compatibility_at_least_at_one() {
        assert!(check_list(&[migration(2, 1)]).is_err());
        assert!(check_list(&[migration(1, 0)]).is_err());
        check_list(&[migration(1, 1)]).expect("valid");
        check_list(&[]).expect("an empty list is well formed");
    }

    #[test]
    fn the_lock_spells_siphonsb() {
        assert_eq!(MIGRATION_LOCK.to_be_bytes(), *b"SIPHONSB");
    }

    #[test]
    fn the_liveness_window_is_what_the_gate_reads() {
        // The gate's SQL is built from the one membership rule, so it follows the constant.
        let condition = is_live("instances");
        assert!(condition.contains(&INSTANCE_LIVENESS.as_secs().to_string()));
    }
}

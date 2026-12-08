//! Storage against a real Postgres: the migration runner and its rolling-upgrade gates, the instance
//! registry, and the pool retrying what a failover interrupts.
//!
//! Needs the `postgres-tests` feature and SIPHON_SBC_TEST_DATABASE_URL, a URL for a role that may create
//! databases, roles' settings (`ALTER DATABASE`) and terminate its own backends: a superuser's.

#![cfg(feature = "postgres-tests")]
// Test helpers unwrap: a failure here is the test failing, which is what should happen.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::time::Duration;

use siphon_sbc_core::db::{Connection, Database};
use siphon_sbc_core::instances::{self, NodeId};
use siphon_sbc_core::migrate::{
    MIGRATIONS, Migration, MigrationError, SCHEMA, latest_version, migrate, schema_version,
};
use siphon_sbc_core::testing::{TestDatabase, server_config};
use tokio_postgres::error::SqlState;

fn migration(
    version: i32,
    name: &'static str,
    compatible_from: i32,
    sql: &'static str,
) -> Migration {
    Migration {
        version,
        name,
        compatible_from,
        sql,
    }
}

fn node(name: &str) -> NodeId {
    NodeId::parse(name).expect("a node id")
}

// ---------------------------------------------------------------------------------------------------
// The migration runner.

#[tokio::test]
async fn the_shipped_list_is_contiguous_and_applies_once() {
    let versions: Vec<i32> = MIGRATIONS
        .iter()
        .map(|migration| migration.version)
        .collect();
    let counting: Vec<i32> = (1..=latest_version()).collect();
    assert_eq!(versions, counting, "versions count up from 1 by one");

    let test = TestDatabase::empty().await.expect("test database");
    let mut connection = test.database.get().await.expect("connection");
    let first = migrate(&mut connection, MIGRATIONS).await.expect("migrate");
    assert_eq!(
        first.applied, versions,
        "a fresh database gets every migration"
    );
    assert_eq!(first.schema_version, latest_version());
    assert_eq!(
        versions,
        [1, 2, 3],
        "instances, tenancy and the audit log, in order"
    );
    let second = migrate(&mut connection, MIGRATIONS)
        .await
        .expect("migrate again");
    assert!(second.applied.is_empty(), "nothing is applied twice");
    assert_eq!(second.schema_version, latest_version());
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_list_with_a_gap_is_refused_before_anything_runs() {
    let test = TestDatabase::empty().await.expect("test database");
    let mut connection = test.database.get().await.expect("connection");
    let one = migration(1, "initial", 1, MIGRATIONS[0].sql);
    let three = migration(3, "skipped two", 1, "CREATE TABLE gap (id integer)");
    let error = migrate(&mut connection, &[one, three])
        .await
        .expect_err("a gap");
    assert!(matches!(error, MigrationError::Malformed(_)), "{error}");
    // Nothing ran, not even the first migration: the database is still unmigrated.
    assert_eq!(schema_version(&*connection).await.expect("version"), 0);
    // The positive control: the same migrations without the gap apply.
    let two = migration(2, "no gap", 1, "CREATE TABLE gap (id integer)");
    let report = migrate(&mut connection, &[one, two])
        .await
        .expect("contiguous");
    assert_eq!(report.applied, vec![1, 2]);
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn the_schema_version_is_the_newest_migration_applied_and_zero_before_any() {
    let test = TestDatabase::empty().await.expect("test database");
    let mut connection = test.database.get().await.expect("connection");
    assert_eq!(
        schema_version(&*connection).await.expect("version"),
        0,
        "a database never migrated"
    );
    let one = migration(1, "initial", 1, MIGRATIONS[0].sql);
    let two = migration(2, "add notes", 1, "CREATE TABLE notes (id integer)");
    migrate(&mut connection, &[one])
        .await
        .expect("migrate part of the way");
    assert_eq!(schema_version(&*connection).await.expect("version"), 1);
    migrate(&mut connection, &[one, two])
        .await
        .expect("migrate the rest");
    assert_eq!(schema_version(&*connection).await.expect("version"), 2);
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn everything_is_made_in_the_schema_and_nothing_in_public() {
    let test = TestDatabase::empty().await.expect("test database");
    // Another application's bookkeeping in `public`, which must be neither read nor written.
    let mut connection = test.database.get().await.expect("connection");
    connection
        .batch_execute(
            "CREATE TABLE public.schema_migrations (version text); \
             INSERT INTO public.schema_migrations VALUES ('another application')",
        )
        .await
        .expect("another application's table");
    migrate(&mut connection, MIGRATIONS).await.expect("migrate");
    let tables = |schema: &'static str| {
        let connection = &connection;
        async move {
            let rows = connection
                .query(
                    "SELECT table_name::text FROM information_schema.tables \
                     WHERE table_schema = $1 ORDER BY table_name",
                    &[&schema],
                )
                .await
                .expect("tables");
            rows.iter()
                .map(|row| row.get::<_, String>(0))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        tables(SCHEMA).await,
        ["audit_log", "instances", "schema_migrations", "tenants"]
    );
    assert_eq!(
        tables("public").await,
        ["schema_migrations"],
        "only the other application's table is in public"
    );
    let theirs: String = connection
        .query_one("SELECT version FROM public.schema_migrations", &[])
        .await
        .expect("their row")
        .get(0);
    assert_eq!(theirs, "another application");
    // The pool's connections look in the schema, so unqualified SQL reaches ours and not theirs.
    let search_path: String = connection
        .query_one("SHOW search_path", &[])
        .await
        .expect("search path")
        .get(0);
    assert_eq!(search_path, SCHEMA);
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn an_older_release_runs_against_expanded_schemas_but_not_contracted_ones() {
    let test = TestDatabase::empty().await.expect("test database");
    let mut connection = test.database.get().await.expect("connection");
    let one = migration(1, "initial", 1, MIGRATIONS[0].sql);
    let expanding = migration(2, "add notes", 1, "CREATE TABLE notes (id integer)");
    migrate(&mut connection, &[one, expanding])
        .await
        .expect("new release migrates");
    // The old release knows only migration 1; migration 2 declared it still works.
    migrate(&mut connection, &[one])
        .await
        .expect("old release still starts");

    let contracting = migration(3, "drop notes", 3, "DROP TABLE notes");
    migrate(&mut connection, &[one, expanding, contracting])
        .await
        .expect("newest release migrates");
    let refused = migrate(&mut connection, &[one]).await.expect_err("too new");
    assert!(
        matches!(
            refused,
            MigrationError::TooNew {
                applied: 3,
                needs: 3,
                known: 1
            }
        ),
        "{refused}"
    );
    // The positive control: the release that knows migration 3 still starts.
    migrate(&mut connection, &[one, expanding, contracting])
        .await
        .expect("the newest release starts again");
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_database_migrated_by_a_different_build_is_refused() {
    let test = TestDatabase::empty().await.expect("test database");
    let mut connection = test.database.get().await.expect("connection");
    let one = migration(1, "initial", 1, MIGRATIONS[0].sql);
    let two = migration(2, "add notes", 1, "CREATE TABLE notes (id integer)");
    migrate(&mut connection, &[one, two])
        .await
        .expect("migrate");
    let renamed = migration(2, "something else", 1, "");
    let diverged = migrate(&mut connection, &[one, renamed])
        .await
        .expect_err("diverged");
    assert!(
        matches!(diverged, MigrationError::Diverged { version: 2, .. }),
        "{diverged}"
    );
    // The positive control: the same list under the name the database recorded.
    migrate(&mut connection, &[one, two])
        .await
        .expect("the same build");
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_contracting_migration_waits_for_older_instances_to_stop() {
    let test = TestDatabase::migrated().await.expect("test database");
    // A release from before the next migrations, still running: it knows this release's schema and
    // nothing later.
    let current = latest_version();
    let old = instances::register(&test.database, &node("sbc-old"), "0.1.0", current)
        .await
        .expect("register");
    let mut connection = test.database.get().await.expect("connection");

    // Two migrations after the ones this release ships: one that only adds, and so keeps the
    // compatibility the shipped list ends with, and one that takes away.
    let compatible_now = MIGRATIONS.last().expect("migrations").compatible_from;
    let next = current + 1;
    let expanding = migration(
        next,
        "add notes",
        compatible_now,
        "CREATE TABLE notes (id integer)",
    );
    let contracting = migration(next + 1, "drop notes", next, "DROP TABLE notes");
    let mut with_expanding = MIGRATIONS.to_vec();
    with_expanding.push(expanding);
    let mut with_both = with_expanding.clone();
    with_both.push(contracting);

    migrate(&mut connection, &with_expanding)
        .await
        .expect("an expanding migration runs next to the old release");

    let blocked = migrate(&mut connection, &with_both)
        .await
        .expect_err("the old release is still running");
    assert!(
        matches!(
            &blocked,
            MigrationError::OlderInstancesRunning { oldest, needs, .. }
                if *oldest == current && *needs == next
        ),
        "{blocked}"
    );
    assert!(
        blocked
            .to_string()
            .contains(&format!("release 0.1.0 (schema {current})")),
        "{blocked}"
    );
    // The refusal rolled back with its transaction: the contracting migration is not half applied.
    assert_eq!(schema_version(&*connection).await.expect("version"), next);
    let running = instances::live(&test.database).await.expect("running");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].release, "0.1.0");

    instances::deregister(&test.database, &old)
        .await
        .expect("old release stops");
    let report = migrate(&mut connection, &with_both)
        .await
        .expect("nothing in the way any more");
    assert_eq!(report.applied, vec![next + 1]);
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn only_an_instance_that_is_running_and_older_blocks_a_contracting_migration() {
    let test = TestDatabase::migrated().await.expect("test database");
    let current = latest_version();
    let next = current + 1;
    let mut list = MIGRATIONS.to_vec();
    list.push(migration(next, "contract", next, "SELECT 1"));
    let mut connection = test.database.get().await.expect("connection");

    // An older instance that is beating blocks it: the positive control for what follows.
    let older = instances::register(&test.database, &node("sbc-older"), "0.1.0", current)
        .await
        .expect("register");
    let blocked = migrate(&mut connection, &list)
        .await
        .expect_err("an older release is running");
    assert!(
        matches!(blocked, MigrationError::OlderInstancesRunning { .. }),
        "{blocked}"
    );

    // The same instance once its heartbeat stopped is not running, and an instance already at the
    // schema the migration needs was never in the way.
    connection
        .execute(
            "UPDATE instances SET heartbeat_at = now() - interval '31 seconds' WHERE id = $1::text::uuid",
            &[&older.id],
        )
        .await
        .expect("age the older instance");
    instances::register(&test.database, &node("sbc-newer"), "0.2.0", next)
        .await
        .expect("register a newer release");
    let report = migrate(&mut connection, &list)
        .await
        .expect("nothing running is older");
    assert_eq!(report.applied, vec![next]);
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn two_instances_starting_together_apply_each_migration_once() {
    let test = TestDatabase::empty().await.expect("test database");
    // The second migration is slow, so the two runners overlap for certain: without the advisory lock
    // both would try to create the table and one would fail.
    let one = migration(1, "initial", 1, MIGRATIONS[0].sql);
    let slow = migration(
        2,
        "slow table",
        1,
        "SELECT pg_sleep(1); CREATE TABLE slow (id integer)",
    );
    let list = [one, slow];
    let mut first = test.database.get().await.expect("connection");
    let mut second = test.database.get().await.expect("connection");
    let (a, b) = tokio::join!(migrate(&mut first, &list), migrate(&mut second, &list));
    let a = a.expect("the first instance");
    let b = b.expect("the second instance");
    let mut applied: Vec<i32> = a.applied.iter().chain(&b.applied).copied().collect();
    applied.sort_unstable();
    assert_eq!(applied, vec![1, 2], "each migration applied by exactly one");
    assert_eq!((a.schema_version, b.schema_version), (2, 2));
    // The positive control: run alone, a runner applies everything itself, which is what the one that
    // got the lock first did here.
    let alone = TestDatabase::empty().await.expect("test database");
    let mut connection = alone.database.get().await.expect("connection");
    let report = migrate(&mut connection, &list).await.expect("alone");
    assert_eq!(report.applied, vec![1, 2]);
    drop((first, second, connection));
    test.finish().await.expect("cleanup");
    alone.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_failing_migration_leaves_nothing_behind_and_is_not_recorded() {
    let test = TestDatabase::empty().await.expect("test database");
    let mut connection = test.database.get().await.expect("connection");
    let one = migration(1, "initial", 1, MIGRATIONS[0].sql);
    let broken = migration(
        2,
        "half done",
        1,
        "CREATE TABLE half (id integer); SELECT 1 / 0",
    );
    migrate(&mut connection, &[one, broken])
        .await
        .expect_err("division by zero");
    assert_eq!(schema_version(&*connection).await.expect("version"), 1);
    let half: bool = connection
        .query_one("SELECT to_regclass('half') IS NOT NULL", &[])
        .await
        .expect("look")
        .get(0);
    assert!(!half, "the table of a failed migration was kept");
    // The positive control: the repaired migration applies.
    let repaired = migration(2, "half done", 1, "CREATE TABLE half (id integer)");
    let report = migrate(&mut connection, &[one, repaired])
        .await
        .expect("repaired");
    assert_eq!(report.applied, vec![2]);
    drop(connection);
    test.finish().await.expect("cleanup");
}

// ---------------------------------------------------------------------------------------------------
// The instance registry.

#[tokio::test]
async fn the_registry_has_the_columns_the_registry_reads() {
    let test = TestDatabase::migrated().await.expect("test database");
    let connection = test.database.get().await.expect("connection");
    let rows = connection
        .query(
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = $1 AND table_name = 'instances' ORDER BY column_name",
            &[&SCHEMA],
        )
        .await
        .expect("columns");
    let columns: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(
        columns,
        [
            "heartbeat_at",
            "id",
            "node_id",
            "release",
            "schema_version",
            "started_at"
        ]
    );
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn two_nodes_on_one_database_are_both_live_under_their_own_ids() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    assert!(instances::live(database).await.expect("live").is_empty());
    let first = instances::register(database, &node("sbc-node-a"), "0.1.0", latest_version())
        .await
        .expect("register");
    let second = instances::register(database, &node("sbc-node-b"), "0.1.0", latest_version())
        .await
        .expect("register");
    assert_ne!(first.id, second.id);
    let live = instances::live(database).await.expect("live");
    assert_eq!(live.len(), 2);
    let mut nodes: Vec<&str> = live
        .iter()
        .map(|instance| instance.node_id.as_str())
        .collect();
    nodes.sort_unstable();
    assert_eq!(nodes, ["sbc-node-a", "sbc-node-b"]);
    for instance in &live {
        assert_eq!(instance.release, "0.1.0");
        assert_eq!(instance.schema_version, latest_version());
        assert!(instance.heartbeat_at >= instance.started_at);
    }
    // The registry reports what registered, in the schema order the gate wants.
    assert_eq!(live[0].id, first.id);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_node_whose_heartbeat_stopped_is_no_longer_a_member_until_it_beats() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let stalled = instances::register(database, &node("sbc-node-a"), "test", latest_version())
        .await
        .expect("register");
    let beating = instances::register(database, &node("sbc-node-b"), "test", latest_version())
        .await
        .expect("register");
    // The window is the database's clock against the row's last beat, so age the row rather than wait.
    database
        .get()
        .await
        .expect("connection")
        .execute(
            "UPDATE instances SET heartbeat_at = now() - interval '31 seconds' WHERE id = $1::text::uuid",
            &[&stalled.id],
        )
        .await
        .expect("age the stalled node");
    let live = instances::live(database).await.expect("live");
    let ids: Vec<&str> = live.iter().map(|instance| instance.id.as_str()).collect();
    // The positive control is the other node, which is still listed by the same query.
    assert_eq!(ids, [beating.id.as_str()]);
    // A beat puts it back.
    instances::heartbeat(database, &stalled, "test", latest_version())
        .await
        .expect("beat");
    assert_eq!(instances::live(database).await.expect("live").len(), 2);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_heartbeat_refreshes_its_own_row_and_puts_back_one_that_is_gone() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let registration = instances::register(database, &node("sbc-node-a"), "0.1.0", 1)
        .await
        .expect("register");
    let connection = database.get().await.expect("connection");
    connection
        .execute(
            "UPDATE instances SET heartbeat_at = now() - interval '20 seconds'",
            &[],
        )
        .await
        .expect("age");
    let before = instances::live(database).await.expect("live")[0].heartbeat_at;
    instances::heartbeat(database, &registration, "0.1.0", 1)
        .await
        .expect("beat");
    let after = instances::live(database).await.expect("live");
    assert_eq!(after.len(), 1, "a beat refreshes the row, not adds one");
    assert_eq!(after[0].id, registration.id);
    assert!(after[0].heartbeat_at > before);

    // Removed by hand: the next beat puts the process back under the same id and node.
    connection
        .execute("DELETE FROM instances", &[])
        .await
        .expect("remove");
    assert!(instances::live(database).await.expect("live").is_empty());
    instances::heartbeat(database, &registration, "0.1.0", 1)
        .await
        .expect("beat");
    let back = instances::live(database).await.expect("live");
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].id, registration.id);
    assert_eq!(back[0].node_id, "sbc-node-a");
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_heartbeat_prunes_what_crashed_a_day_ago_and_only_that() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let crashed = instances::register(database, &node("sbc-crashed"), "0.1.0", 1)
        .await
        .expect("register");
    let recent = instances::register(database, &node("sbc-recent"), "0.1.0", 1)
        .await
        .expect("register");
    let running = instances::register(database, &node("sbc-running"), "0.1.0", 1)
        .await
        .expect("register");
    let connection = database.get().await.expect("connection");
    connection
        .execute(
            "UPDATE instances SET heartbeat_at = now() - interval '25 hours' WHERE id = $1::text::uuid",
            &[&crashed.id],
        )
        .await
        .expect("age");
    connection
        .execute(
            "UPDATE instances SET heartbeat_at = now() - interval '23 hours' WHERE id = $1::text::uuid",
            &[&recent.id],
        )
        .await
        .expect("age");
    instances::heartbeat(database, &running, "0.1.0", 1)
        .await
        .expect("beat");
    let remaining: Vec<String> = connection
        .query("SELECT id::text FROM instances ORDER BY node_id", &[])
        .await
        .expect("rows")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(!remaining.contains(&crashed.id), "a day-old row is pruned");
    assert!(remaining.contains(&recent.id), "a recent row is kept");
    assert!(remaining.contains(&running.id));
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn deregistering_removes_this_process_and_no_other() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let leaving = instances::register(database, &node("sbc-node-a"), "test", latest_version())
        .await
        .expect("register");
    let staying = instances::register(database, &node("sbc-node-b"), "test", latest_version())
        .await
        .expect("register");
    instances::deregister(database, &leaving)
        .await
        .expect("deregister");
    let live = instances::live(database).await.expect("live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, staying.id);
    // Deregistering twice is not an error: a clean shutdown after a pruned row still shuts down.
    instances::deregister(database, &leaving)
        .await
        .expect("again");
    assert_eq!(instances::live(database).await.expect("live").len(), 1);
    test.finish().await.expect("cleanup");
}

// ---------------------------------------------------------------------------------------------------
// The pool through a failover.

/// A connection to the test server as the superuser, on the pool's own checkout.
async fn superuser(database: &Database) -> Connection {
    database.get().await.expect("connection")
}

async fn backend(connection: &Connection) -> i32 {
    connection
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .expect("pid")
        .get(0)
}

async fn rows(database: &Database) -> i64 {
    superuser(database)
        .await
        .query_one("SELECT count(*) FROM written", &[])
        .await
        .expect("count")
        .get(0)
}

/// A pool of one connection over a fresh database holding one table (in the schema every pool connection
/// has as its search path, which a migration would have made), so every checkout is the same connection
/// until something replaces it.
async fn one_connection() -> (TestDatabase, Database) {
    let test = TestDatabase::empty().await.expect("database");
    let mut config = server_config().expect("the test server");
    config.dbname(test.name());
    let pool = Database::with_postgres_config(config, 1, None).expect("pool");
    superuser(&pool)
        .await
        .batch_execute(&format!(
            "CREATE SCHEMA {SCHEMA}; CREATE TABLE written (id int)"
        ))
        .await
        .expect("table");
    (test, pool)
}

/// End `pid`'s connection from another one, as a failover ends every connection to the old primary.
async fn terminate(test: &TestDatabase, pid: i32) {
    let ended: bool = superuser(&test.database)
        .await
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .await
        .expect("terminate")
        .get(0);
    assert!(ended);
    // Let the server close it before the next statement, as it would have during a failover.
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test]
async fn a_write_a_read_only_server_refused_is_retried_once_on_a_fresh_connection() {
    let (test, pool) = one_connection().await;
    let connection = pool.get().await.expect("connection");
    let refused_on = backend(&connection).await;
    // What a demoted primary is to its old connections: open, and refusing every write with 25006.
    connection
        .batch_execute("SET default_transaction_read_only = on")
        .await
        .expect("read only");
    let written = connection
        .execute("INSERT INTO written VALUES (1)", &[])
        .await
        .expect("retried on a fresh connection");
    assert_eq!(written, 1);
    let retried_on = backend(&connection).await;
    assert_ne!(refused_on, retried_on, "it was not a fresh connection");
    assert_eq!(pool.retries(), 1);
    drop(connection);
    assert_eq!(rows(&pool).await, 1, "written exactly once");
    // The refusing connection is gone; the fresh one is what the pool hands out now.
    let next = pool.get().await.expect("connection");
    assert_eq!(backend(&next).await, retried_on);
    let read_only: String = next
        .query_one("SHOW default_transaction_read_only", &[])
        .await
        .expect("show")
        .get(0);
    assert_eq!(read_only, "off");
    drop(next);
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_second_failure_surfaces_rather_than_retrying_again() {
    let (test, pool) = one_connection().await;
    let name = test.name().to_owned();
    // Every new connection read-only too, so the fresh connection a retry makes refuses the write again.
    superuser(&test.database)
        .await
        .batch_execute(&format!(
            "ALTER DATABASE {name} SET default_transaction_read_only = on"
        ))
        .await
        .expect("read only");
    let connection = pool.get().await.expect("connection");
    let refused_on = backend(&connection).await;
    // The pooled connection was made before the database was, so it is made read-only by hand.
    connection
        .batch_execute("SET default_transaction_read_only = on")
        .await
        .expect("read only");
    let error = connection
        .execute("INSERT INTO written VALUES (1)", &[])
        .await
        .expect_err("read only twice");
    assert_eq!(error.code(), Some(&SqlState::READ_ONLY_SQL_TRANSACTION));
    assert_eq!(
        pool.retries(),
        1,
        "it retried more than once, or not at all"
    );
    // Once retried, a connection never retries again.
    let error = connection
        .execute("INSERT INTO written VALUES (2)", &[])
        .await
        .expect_err("read only again");
    assert_eq!(error.code(), Some(&SqlState::READ_ONLY_SQL_TRANSACTION));
    assert_eq!(pool.retries(), 1);
    drop(connection);
    // A connection whose retry failed as a failover would is not pooled again.
    let next = pool.get().await.expect("connection");
    let now = backend(&next).await;
    assert_ne!(now, refused_on);
    drop(next);
    superuser(&test.database)
        .await
        .batch_execute(&format!(
            "ALTER DATABASE {name} RESET default_transaction_read_only"
        ))
        .await
        .expect("reset");
    assert_eq!(rows(&test.database).await, 0);
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_write_that_lost_its_connection_is_never_retried() {
    let (test, pool) = one_connection().await;
    let connection = pool.get().await.expect("connection");
    terminate(&test, backend(&connection).await).await;
    connection
        .execute("INSERT INTO written VALUES (1)", &[])
        .await
        .expect_err("the connection is gone, and the write may have committed");
    assert_eq!(
        pool.retries(),
        0,
        "a write was retried after a lost connection"
    );
    drop(connection);
    assert_eq!(rows(&pool).await, 0);
    // The positive control: the pool recovers on its own for the next checkout, and writes there.
    pool.get()
        .await
        .expect("connection")
        .execute("INSERT INTO written VALUES (1)", &[])
        .await
        .expect("a fresh checkout writes");
    assert_eq!(rows(&pool).await, 1);
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_read_that_lost_its_connection_is_retried() {
    let (test, pool) = one_connection().await;
    let connection = pool.get().await.expect("connection");
    let lost = backend(&connection).await;
    terminate(&test, lost).await;
    let one: i32 = connection
        .query_one("SELECT 1", &[])
        .await
        .expect("retried")
        .get(0);
    assert_eq!(one, 1);
    assert_eq!(pool.retries(), 1);
    assert_ne!(backend(&connection).await, lost);
    drop(connection);
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_transaction_that_could_not_begin_begins_again_on_a_fresh_connection() {
    let (test, pool) = one_connection().await;
    let mut connection = pool.get().await.expect("connection");
    terminate(&test, backend(&connection).await).await;
    let transaction = connection.transaction().await.expect("begun again");
    transaction
        .execute("INSERT INTO written VALUES (1)", &[])
        .await
        .expect("insert");
    transaction.commit().await.expect("commit");
    assert_eq!(pool.retries(), 1);
    drop(connection);
    assert_eq!(rows(&pool).await, 1);
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_transaction_on_a_healthy_connection_does_not_retry() {
    // The positive control for the retry of a begin: nothing failed, so nothing was retried.
    let (test, pool) = one_connection().await;
    let mut connection = pool.get().await.expect("connection");
    let transaction = connection.transaction().await.expect("begun");
    transaction
        .execute("INSERT INTO written VALUES (1)", &[])
        .await
        .expect("insert");
    transaction.commit().await.expect("commit");
    assert_eq!(pool.retries(), 0);
    drop(connection);
    assert_eq!(rows(&pool).await, 1);
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_host_list_finds_the_writable_server_past_one_that_is_down() {
    let test = TestDatabase::empty().await.expect("database");
    let server = server_config().expect("the test server");
    let host = match &server.get_hosts()[0] {
        tokio_postgres::config::Host::Tcp(host) => host.clone(),
        other => panic!("the test server is reached over TCP, not {other:?}"),
    };
    let port = server.get_ports().first().copied().unwrap_or(5432);
    let user = server.get_user().expect("user");
    let password = std::str::from_utf8(server.get_password().expect("password")).expect("utf-8");
    // Port 1 on loopback answers nothing: the first host of the list is down, as a failed primary is.
    let url = format!(
        "postgresql://{user}:{password}@127.0.0.1:1,{host}:{port}/{}?target_session_attrs=read-write&connect_timeout=2",
        test.name()
    );
    let pool =
        Database::with_postgres_config(url.parse().expect("a host list"), 1, None).expect("pool");
    let found = pool.server().await.expect("the second host");
    assert!(!found.in_recovery);
    // The port the server sees itself on, which a container maps: only that there is one.
    assert!(found.port.is_some());
    assert!(found.address.is_some());
    drop(pool);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn waiting_for_the_database_returns_once_it_answers_and_gives_up_when_it_never_does() {
    let test = TestDatabase::empty().await.expect("database");
    test.database
        .wait_until_reachable(1)
        .await
        .expect("a reachable database answers at once");
    // Port 1 on loopback refuses connections: one attempt, no wait, an error.
    let unreachable = Database::with_postgres_config(
        "postgresql://nobody@127.0.0.1:1/none"
            .parse()
            .expect("a URL"),
        1,
        None,
    )
    .expect("pool");
    unreachable
        .wait_until_reachable(1)
        .await
        .expect_err("nothing listens");
    drop(unreachable);
    test.finish().await.expect("cleanup");
}

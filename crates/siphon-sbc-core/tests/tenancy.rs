//! Tenancy against a real Postgres: tenants, the audit log that records every change to them, and the
//! scope that decides who may do what.
//!
//! Needs the `postgres-tests` feature and SIPHON_SBC_TEST_DATABASE_URL, as `tests/postgres.rs` does.

#![cfg(feature = "postgres-tests")]
// Test helpers unwrap: a failure here is the test failing, which is what should happen.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use siphon_sbc_core::audit::{Actor, AuditEntry};
use siphon_sbc_core::db::Database;
use siphon_sbc_core::error::Error;
use siphon_sbc_core::scope::{Scope, TenantId};
use siphon_sbc_core::tenants::{self, Tenant, TenantName, TenantSlug, TenantStatus};
use siphon_sbc_core::testing::TestDatabase;
use tokio_postgres::error::SqlState;

fn slug(text: &str) -> TenantSlug {
    TenantSlug::parse(text).expect("a slug")
}

fn name(text: &str) -> TenantName {
    TenantName::parse(text).expect("a name")
}

async fn create(database: &Database, text: &str) -> Tenant {
    tenants::create(
        database,
        &Scope::Platform,
        &Actor::Cli,
        &slug(text),
        &name(&format!("Tenant {text}")),
    )
    .await
    .expect("create")
}

async fn count(database: &Database, table: &str) -> i64 {
    database
        .get()
        .await
        .expect("connection")
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])
        .await
        .expect("count")
        .get(0)
}

/// The audit entries as (actor kind, actor id, action, target kind, target id, tenant), oldest first.
type Row = (String, String, String, String, String, Option<String>);

async fn audit(database: &Database) -> Vec<Row> {
    database
        .get()
        .await
        .expect("connection")
        .query(
            "SELECT actor_kind, actor_id, action, target_kind, target_id, tenant_id::text
             FROM audit_log ORDER BY id",
            &[],
        )
        .await
        .expect("audit")
        .iter()
        .map(|row| {
            (
                row.get(0),
                row.get(1),
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_tenant_is_created_listed_suspended_and_activated() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let platform = Scope::Platform;

    assert!(
        tenants::list(database, &platform)
            .await
            .expect("list")
            .is_empty()
    );

    let acme = create(database, "acme").await;
    assert_eq!(acme.slug, "acme");
    assert_eq!(acme.name, "Tenant acme");
    assert_eq!(acme.status, TenantStatus::Active);
    create(database, "beta").await;

    // Listed by slug, with what create returned.
    let listed = tenants::list(database, &platform).await.expect("list");
    assert_eq!(
        listed
            .iter()
            .map(|tenant| tenant.slug.as_str())
            .collect::<Vec<_>>(),
        ["acme", "beta"]
    );
    assert_eq!(listed[0], acme);
    assert_eq!(
        tenants::get(database, &platform, &acme.id)
            .await
            .expect("get"),
        acme
    );
    assert_eq!(
        tenants::get_by_slug(database, &platform, &slug("acme"))
            .await
            .expect("by slug"),
        acme
    );

    let suspended = tenants::suspend(database, &platform, &Actor::Cli, &slug("acme"))
        .await
        .expect("suspend");
    assert!(suspended.changed);
    assert_eq!(suspended.tenant.status, TenantStatus::Suspended);
    let stored = tenants::get(database, &platform, &acme.id)
        .await
        .expect("get");
    assert_eq!(stored.status, TenantStatus::Suspended);
    // Only the one tenant changed.
    let beta = tenants::get_by_slug(database, &platform, &slug("beta"))
        .await
        .expect("beta");
    assert_eq!(beta.status, TenantStatus::Active);

    let activated = tenants::activate(database, &platform, &Actor::Cli, &slug("acme"))
        .await
        .expect("activate");
    assert!(activated.changed);
    assert_eq!(activated.tenant.status, TenantStatus::Active);

    // A tenant that does not exist is a typed error, not an empty success.
    let missing = tenants::suspend(database, &platform, &Actor::Cli, &slug("nobody"))
        .await
        .expect_err("no such tenant");
    assert!(
        matches!(missing, Error::TenantNotFound(ref which) if which == "nobody"),
        "{missing}"
    );

    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn every_change_writes_one_audit_entry_and_a_no_op_writes_none() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let operator = Actor::PlatformOperator("operator-7".into());

    let acme = tenants::create(
        database,
        &Scope::Platform,
        &operator,
        &slug("acme"),
        &name("Acme"),
    )
    .await
    .expect("create");
    tenants::suspend(database, &Scope::Platform, &Actor::Cli, &slug("acme"))
        .await
        .expect("suspend");
    // Already suspended: nothing happens, so nothing is recorded.
    let again = tenants::suspend(database, &Scope::Platform, &Actor::Cli, &slug("acme"))
        .await
        .expect("suspend again");
    assert!(!again.changed);
    tenants::activate(database, &Scope::Platform, &Actor::System, &slug("acme"))
        .await
        .expect("activate");

    let id = Some(acme.id.to_string());
    let tenant = |kind: &str, actor: &str, action: &str| -> Row {
        (
            kind.into(),
            actor.into(),
            action.into(),
            "tenant".into(),
            acme.id.to_string(),
            id.clone(),
        )
    };
    assert_eq!(
        audit(database).await,
        [
            tenant("platform_operator", "operator-7", "tenant.create"),
            tenant("cli", "cli", "tenant.suspend"),
            tenant("system", "system", "tenant.activate"),
        ]
    );

    // The detail says what changed.
    let details: Vec<String> = database
        .get()
        .await
        .expect("connection")
        .query("SELECT detail::text FROM audit_log ORDER BY id", &[])
        .await
        .expect("detail")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        details,
        [
            r#"{"name": "Acme", "slug": "acme"}"#,
            r#"{"to": "suspended", "from": "active", "slug": "acme"}"#,
            r#"{"to": "active", "from": "suspended", "slug": "acme"}"#,
        ]
    );
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn an_audit_entry_is_written_in_the_transaction_of_its_change() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let acme = create(database, "acme").await;

    // An entry rolled back with its transaction is gone: it describes only what happened.
    let mut connection = database.get().await.expect("connection");
    let transaction = connection.transaction().await.expect("transaction");
    let entry = AuditEntry {
        tenant_id: Some(acme.id.clone()),
        actor: Actor::Cli,
        action: "tenant.rename",
        target_kind: "tenant",
        target_id: acme.id.to_string(),
        detail: serde_json::json!({}),
    };
    entry.record(&transaction).await.expect("record");
    transaction.rollback().await.expect("rollback");
    drop(connection);
    assert_eq!(count(database, "audit_log").await, 1, "only the create");

    // Positive control: the same entry in a committed transaction stays.
    let mut connection = database.get().await.expect("connection");
    let transaction = connection.transaction().await.expect("transaction");
    entry.record(&transaction).await.expect("record");
    transaction.commit().await.expect("commit");
    drop(connection);
    assert_eq!(count(database, "audit_log").await, 2);

    // A platform-level action has no tenant.
    let mut connection = database.get().await.expect("connection");
    let transaction = connection.transaction().await.expect("transaction");
    AuditEntry {
        tenant_id: None,
        actor: Actor::ApiToken("token-1".into()),
        action: "platform.configure",
        target_kind: "platform",
        target_id: "-".into(),
        detail: serde_json::json!({ "key": "value" }),
    }
    .record(&transaction)
    .await
    .expect("record");
    transaction.commit().await.expect("commit");
    drop(connection);
    let platform_level: i64 = database
        .get()
        .await
        .expect("connection")
        .query_one(
            "SELECT count(*) FROM audit_log WHERE tenant_id IS NULL",
            &[],
        )
        .await
        .expect("count")
        .get(0);
    assert_eq!(platform_level, 1);

    // An action that is not a dotted verb is refused by name, before it reaches the table.
    let mut connection = database.get().await.expect("connection");
    let transaction = connection.transaction().await.expect("transaction");
    let bad = AuditEntry {
        action: "Tenant Rename",
        ..entry
    };
    let error = bad.record(&transaction).await.expect_err("bad action");
    assert!(matches!(error, Error::InvalidAuditAction(_)), "{error}");
    drop(transaction);
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn the_audit_log_refuses_update_delete_and_truncate_but_takes_inserts() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    create(database, "acme").await;
    let connection = database.get().await.expect("connection");

    for statement in [
        "UPDATE audit_log SET actor_id = 'someone else'",
        "DELETE FROM audit_log",
        "TRUNCATE audit_log",
    ] {
        let error = connection
            .batch_execute(statement)
            .await
            .expect_err(statement);
        assert_eq!(
            error.code(),
            Some(&SqlState::RESTRICT_VIOLATION),
            "{statement}: {error}"
        );
    }
    // The refusals changed nothing.
    let actor: String = connection
        .query_one("SELECT actor_id FROM audit_log", &[])
        .await
        .expect("the entry is still there")
        .get(0);
    assert_eq!(actor, "cli");

    // Positive control: appending is what the table is for.
    connection
        .execute(
            "INSERT INTO audit_log (actor_kind, actor_id, action, target_kind, target_id)
             VALUES ('system', 'system', 'platform.check', 'platform', '-')",
            &[],
        )
        .await
        .expect("an insert");
    drop(connection);
    assert_eq!(count(database, "audit_log").await, 2);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn the_schema_itself_refuses_a_bad_slug_status_actor_and_action() {
    let test = TestDatabase::migrated().await.expect("test database");
    let connection = test.database.get().await.expect("connection");
    let refused = |statement: &'static str| {
        let connection = &connection;
        async move {
            let error = connection
                .execute(statement, &[])
                .await
                .expect_err(statement);
            assert_eq!(
                error.code(),
                Some(&SqlState::CHECK_VIOLATION),
                "{statement}: {error}"
            );
        }
    };
    refused("INSERT INTO tenants (slug, name) VALUES ('Upper', 'x')").await;
    refused("INSERT INTO tenants (slug, name) VALUES ('-edge', 'x')").await;
    refused("INSERT INTO tenants (slug, name) VALUES ('ok', ' padded ')").await;
    refused("INSERT INTO tenants (slug, name, status) VALUES ('ok', 'x', 'deleted')").await;
    refused(
        "INSERT INTO audit_log (actor_kind, actor_id, action, target_kind, target_id)
         VALUES ('robot', 'r', 'a.b', 'x', 'y')",
    )
    .await;
    refused(
        "INSERT INTO audit_log (actor_kind, actor_id, action, target_kind, target_id)
         VALUES ('cli', 'cli', 'nodots', 'x', 'y')",
    )
    .await;
    // Positive control: a well-formed row passes the same checks.
    connection
        .execute("INSERT INTO tenants (slug, name) VALUES ('ok', 'x')", &[])
        .await
        .expect("a valid tenant");
    drop(connection);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_duplicate_slug_is_a_typed_error_that_leaves_nothing_behind() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    create(database, "acme").await;
    assert_eq!(count(database, "audit_log").await, 1);

    let error = tenants::create(
        database,
        &Scope::Platform,
        &Actor::Cli,
        &slug("acme"),
        &name("Another Acme"),
    )
    .await
    .expect_err("taken");
    assert!(
        matches!(error, Error::DuplicateSlug(ref taken) if taken == "acme"),
        "{error}"
    );
    assert!(
        !error.to_string().to_lowercase().contains("sqlstate"),
        "{error}"
    );
    assert_eq!(count(database, "tenants").await, 1);
    assert_eq!(
        count(database, "audit_log").await,
        1,
        "the refused create left no entry"
    );

    // Positive control: a different slug is accepted.
    create(database, "acme-2").await;
    assert_eq!(count(database, "tenants").await, 2);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn only_the_platform_creates_suspends_activates_and_lists() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let acme = create(database, "acme").await;
    let beta = create(database, "beta").await;
    let as_acme = Scope::Tenant(acme.id.clone());
    let entries_before = count(database, "audit_log").await;

    let refused = |error: Error, operation: &str| {
        assert!(
            matches!(&error, Error::ScopeRefused { operation: attempted, scope } if *attempted == operation && *scope == as_acme),
            "{operation}: {error}"
        );
    };
    refused(
        tenants::create(
            database,
            &as_acme,
            &Actor::Cli,
            &slug("gamma"),
            &name("Gamma"),
        )
        .await
        .expect_err("create"),
        "create a tenant",
    );
    refused(
        tenants::list(database, &as_acme).await.expect_err("list"),
        "list tenants",
    );
    // Not even its own tenant: suspending is the platform's.
    refused(
        tenants::suspend(database, &as_acme, &Actor::Cli, &slug("acme"))
            .await
            .expect_err("suspend own"),
        "suspend a tenant",
    );
    refused(
        tenants::activate(database, &as_acme, &Actor::Cli, &slug("beta"))
            .await
            .expect_err("activate other"),
        "activate a tenant",
    );
    // Nothing the refusals attempted took effect.
    assert_eq!(count(database, "tenants").await, 2);
    assert_eq!(count(database, "audit_log").await, entries_before);
    let acme_now = tenants::get(database, &Scope::Platform, &acme.id)
        .await
        .expect("get");
    assert_eq!(acme_now.status, TenantStatus::Active);

    // Positive controls: the platform does each of them.
    tenants::create(
        database,
        &Scope::Platform,
        &Actor::Cli,
        &slug("gamma"),
        &name("Gamma"),
    )
    .await
    .expect("platform create");
    assert_eq!(
        tenants::list(database, &Scope::Platform)
            .await
            .expect("list")
            .len(),
        3
    );
    tenants::suspend(database, &Scope::Platform, &Actor::Cli, &slug("beta"))
        .await
        .expect("platform suspend");
    tenants::activate(database, &Scope::Platform, &Actor::Cli, &slug("beta"))
        .await
        .expect("platform activate");
    let beta_now = tenants::get(database, &Scope::Platform, &beta.id)
        .await
        .expect("get");
    assert_eq!(beta_now.status, TenantStatus::Active);
    assert_eq!(count(database, "audit_log").await, entries_before + 3);
    test.finish().await.expect("cleanup");
}

#[tokio::test]
async fn a_tenant_reads_only_itself() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let acme = create(database, "acme").await;
    let beta = create(database, "beta").await;
    let as_acme = Scope::Tenant(acme.id.clone());

    // Positive controls: its own row, by id and by slug.
    assert_eq!(
        tenants::get(database, &as_acme, &acme.id)
            .await
            .expect("own"),
        acme
    );
    assert_eq!(
        tenants::get_by_slug(database, &as_acme, &slug("acme"))
            .await
            .expect("own slug"),
        acme
    );

    // Another tenant's, by id: refused by the scope.
    let error = tenants::get(database, &as_acme, &beta.id)
        .await
        .expect_err("another tenant");
    assert!(
        matches!(
            error,
            Error::ScopeRefused {
                operation: "read a tenant",
                ..
            }
        ),
        "{error}"
    );
    // By slug: indistinguishable from a tenant that does not exist, so a probe learns nothing.
    let probed = tenants::get_by_slug(database, &as_acme, &slug("beta"))
        .await
        .expect_err("another tenant by slug");
    let absent = tenants::get_by_slug(database, &as_acme, &slug("nobody"))
        .await
        .expect_err("no tenant");
    assert!(matches!(probed, Error::TenantNotFound(_)), "{probed}");
    assert!(matches!(absent, Error::TenantNotFound(_)), "{absent}");
    // The platform sees both.
    assert_eq!(
        tenants::get(database, &Scope::Platform, &beta.id)
            .await
            .expect("platform"),
        beta
    );
    // An id that is well formed but unknown is not found, for the platform.
    let unknown = TenantId::parse("00000000-0000-4000-8000-000000000000").expect("an id");
    let error = tenants::get(database, &Scope::Platform, &unknown)
        .await
        .expect_err("unknown");
    assert!(matches!(error, Error::TenantNotFound(_)), "{error}");
    test.finish().await.expect("cleanup");
}

/// The rule migration 2 documents for every later tenant table, shown on two throwaway tables: a row
/// can reference only a row of its own tenant, and the database enforces it.
#[tokio::test]
async fn a_composite_reference_cannot_point_at_another_tenants_row() {
    let test = TestDatabase::migrated().await.expect("test database");
    let database = &test.database;
    let acme = create(database, "acme").await;
    let beta = create(database, "beta").await;
    let connection = database.get().await.expect("connection");
    connection
        .batch_execute(
            "CREATE TABLE widgets (
                 id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 tenant_id uuid NOT NULL REFERENCES tenants (id),
                 UNIQUE (tenant_id, id)
             );
             CREATE TABLE parts (
                 id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                 tenant_id uuid NOT NULL REFERENCES tenants (id),
                 widget_id uuid NOT NULL,
                 FOREIGN KEY (tenant_id, widget_id) REFERENCES widgets (tenant_id, id)
             )",
        )
        .await
        .expect("scratch tables");
    let widget: String = connection
        .query_one(
            "INSERT INTO widgets (tenant_id) VALUES ($1::text::uuid) RETURNING id::text",
            &[&acme.id.as_str()],
        )
        .await
        .expect("widget")
        .get(0);
    let part = |tenant: String| {
        let connection = &connection;
        let widget = widget.clone();
        async move {
            connection
                .execute(
                    "INSERT INTO parts (tenant_id, widget_id)
                     VALUES ($1::text::uuid, $2::text::uuid)",
                    &[&tenant, &widget],
                )
                .await
        }
    };
    // Positive control: the widget's own tenant may reference it.
    part(acme.id.to_string()).await.expect("same tenant");
    // Another tenant may not, even though the widget exists.
    let error = part(beta.id.to_string()).await.expect_err("cross tenant");
    assert_eq!(
        error.code(),
        Some(&SqlState::FOREIGN_KEY_VIOLATION),
        "{error}"
    );
    drop(connection);
    test.finish().await.expect("cleanup");
}

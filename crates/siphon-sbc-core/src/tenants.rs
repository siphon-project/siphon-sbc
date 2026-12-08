//! Tenants: the operators one installation serves.
//!
//! Every function takes the [`Scope`] it runs under and refuses, with [`Error::ScopeRefused`], what that
//! scope may not do: only the platform creates, suspends, activates or lists tenants, and a tenant's own
//! scope reads only that tenant. Every change writes its audit entry in the same transaction
//! ([`crate::audit`]), so a change and its record commit or roll back together.
//!
//! A suspended tenant is a status on its row. This module records it; what a suspended tenant may no
//! longer do is decided where the tenant's traffic and requests are served, from that status.

use std::time::SystemTime;

use serde::Serialize;
use serde_json::json;
use tokio_postgres::Row;
use tokio_postgres::error::SqlState;

use crate::audit::{Actor, AuditEntry};
use crate::db::Database;
use crate::error::{Error, Result};
use crate::instances::timestamp;
use crate::scope::{Scope, TenantId};

/// The longest a slug may be: a DNS label's length.
pub const SLUG_MAX: usize = 63;

/// The longest a tenant's display name may be, in characters.
pub const NAME_MAX: usize = 200;

/// The constraint that keeps slugs unique; a violation of it is [`Error::DuplicateSlug`].
const SLUG_KEY: &str = "tenants_slug_key";

/// A tenant's slug: its short, stable name in URLs, hostnames and the command line.
///
/// A lowercase DNS label: ASCII lowercase letters, digits and `-`, starting and ending with a letter or
/// a digit, at most [`SLUG_MAX`] characters. Uppercase is refused rather than folded, so what an
/// operator types is what is stored.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct TenantSlug(String);

/// Why a slug was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SlugError {
    #[error("a tenant slug cannot be empty")]
    Empty,
    #[error("a tenant slug may have at most {SLUG_MAX} characters")]
    TooLong,
    #[error("a tenant slug may hold only lowercase ASCII letters, digits and '-'")]
    Characters,
    #[error("a tenant slug must start and end with a letter or a digit")]
    Edge,
}

impl TenantSlug {
    /// `text` as a slug, if it is one. Not trimmed: a slug with a space around it is a mistake to
    /// report, not to repair.
    pub fn parse(text: &str) -> std::result::Result<Self, SlugError> {
        if text.is_empty() {
            return Err(SlugError::Empty);
        }
        if text.len() > SLUG_MAX {
            return Err(SlugError::TooLong);
        }
        if !text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(SlugError::Characters);
        }
        if text.starts_with('-') || text.ends_with('-') {
            return Err(SlugError::Edge);
        }
        Ok(Self(text.to_owned()))
    }

    /// The slug as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TenantSlug {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A tenant's display name: free text for people, trimmed, 1 to [`NAME_MAX`] characters, no control
/// characters (it is printed to terminals and written to logs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TenantName(String);

/// Why a display name was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("a tenant name cannot be empty")]
    Empty,
    #[error("a tenant name may have at most {NAME_MAX} characters")]
    TooLong,
    #[error("a tenant name may not hold control characters")]
    ControlCharacters,
}

impl TenantName {
    /// `text`, trimmed, as a name, if it is one.
    pub fn parse(text: &str) -> std::result::Result<Self, NameError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(NameError::Empty);
        }
        if text.chars().count() > NAME_MAX {
            return Err(NameError::TooLong);
        }
        if text.chars().any(char::is_control) {
            return Err(NameError::ControlCharacters);
        }
        Ok(Self(text.to_owned()))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TenantName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Whether a tenant is in service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantStatus {
    Active,
    Suspended,
}

impl TenantStatus {
    /// The status, as the database stores it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "active" => Some(Self::Active),
            "suspended" => Some(Self::Suspended),
            _ => None,
        }
    }
}

impl std::fmt::Display for TenantStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A tenant as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tenant {
    pub id: TenantId,
    pub slug: String,
    pub name: String,
    pub status: TenantStatus,
    pub created_at: jiff::Timestamp,
}

/// What [`suspend`] or [`activate`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusChange {
    /// The tenant as it is now.
    pub tenant: Tenant,
    /// Whether the status changed. `false` when the tenant already had it: nothing is written, and no
    /// audit entry, because nothing happened.
    pub changed: bool,
}

const COLUMNS: &str = "id::text, slug, name, status, created_at";

fn tenant_from(row: &Row) -> Result<Tenant> {
    let id: String = row.get(0);
    let status: String = row.get(3);
    Ok(Tenant {
        id: TenantId::parse(&id).map_err(|error| Error::Corrupt {
            what: "a tenant's id",
            reason: error.to_string(),
        })?,
        slug: row.get(1),
        name: row.get(2),
        status: TenantStatus::parse(&status).ok_or_else(|| Error::Corrupt {
            what: "a tenant's status",
            reason: format!("{status:?} is not a status"),
        })?,
        created_at: timestamp("a tenant's creation time", row.get::<_, SystemTime>(4))?,
    })
}

/// Create a tenant, active. Platform scope only.
///
/// A slug that is taken is [`Error::DuplicateSlug`].
pub async fn create(
    database: &Database,
    scope: &Scope,
    actor: &Actor,
    slug: &TenantSlug,
    name: &TenantName,
) -> Result<Tenant> {
    scope.require_platform("create a tenant")?;
    let mut connection = database.get().await?;
    let transaction = connection.transaction().await?;
    let inserted = transaction
        .query_one(
            &format!("INSERT INTO tenants (slug, name) VALUES ($1, $2) RETURNING {COLUMNS}"),
            &[&slug.as_str(), &name.as_str()],
        )
        .await;
    let row = match inserted {
        Ok(row) => row,
        Err(error)
            if error.code() == Some(&SqlState::UNIQUE_VIOLATION)
                && error
                    .as_db_error()
                    .and_then(tokio_postgres::error::DbError::constraint)
                    == Some(SLUG_KEY) =>
        {
            return Err(Error::DuplicateSlug(slug.to_string()));
        }
        Err(error) => return Err(error.into()),
    };
    let tenant = tenant_from(&row)?;
    AuditEntry {
        tenant_id: Some(tenant.id.clone()),
        actor: actor.clone(),
        action: "tenant.create",
        target_kind: "tenant",
        target_id: tenant.id.to_string(),
        detail: json!({ "slug": tenant.slug, "name": tenant.name }),
    }
    .record(&transaction)
    .await?;
    transaction.commit().await?;
    tracing::info!(tenant = tenant.slug.as_str(), id = %tenant.id, actor = actor.kind(), "tenant created");
    Ok(tenant)
}

/// The tenant `id`. A tenant scope may read only its own; the platform any.
pub async fn get(database: &Database, scope: &Scope, id: &TenantId) -> Result<Tenant> {
    scope.require_sees(id, "read a tenant")?;
    let connection = database.get().await?;
    let row = connection
        .query_opt(
            &format!("SELECT {COLUMNS} FROM tenants WHERE id = $1::text::uuid"),
            &[&id.as_str()],
        )
        .await?
        .ok_or_else(|| Error::TenantNotFound(id.to_string()))?;
    tenant_from(&row)
}

/// The tenant with `slug`. The platform finds any; a tenant scope finds only its own, and another
/// tenant's slug is [`Error::TenantNotFound`], so a slug probe learns nothing about who else exists.
pub async fn get_by_slug(database: &Database, scope: &Scope, slug: &TenantSlug) -> Result<Tenant> {
    let connection = database.get().await?;
    let row = match scope.tenant_id() {
        None => {
            connection
                .query_opt(
                    &format!("SELECT {COLUMNS} FROM tenants WHERE slug = $1"),
                    &[&slug.as_str()],
                )
                .await?
        }
        Some(own) => {
            connection
                .query_opt(
                    &format!(
                        "SELECT {COLUMNS} FROM tenants WHERE slug = $1 AND id = $2::text::uuid"
                    ),
                    &[&slug.as_str(), &own.as_str()],
                )
                .await?
        }
    };
    let row = row.ok_or_else(|| Error::TenantNotFound(slug.to_string()))?;
    tenant_from(&row)
}

/// Every tenant, by slug. Platform scope only.
pub async fn list(database: &Database, scope: &Scope) -> Result<Vec<Tenant>> {
    scope.require_platform("list tenants")?;
    let connection = database.get().await?;
    let rows = connection
        .query(&format!("SELECT {COLUMNS} FROM tenants ORDER BY slug"), &[])
        .await?;
    rows.iter().map(tenant_from).collect()
}

/// Take the tenant `slug` out of service. Platform scope only.
pub async fn suspend(
    database: &Database,
    scope: &Scope,
    actor: &Actor,
    slug: &TenantSlug,
) -> Result<StatusChange> {
    set_status(
        database,
        scope,
        actor,
        slug,
        TenantStatus::Suspended,
        "suspend a tenant",
        "tenant.suspend",
    )
    .await
}

/// Put the tenant `slug` back in service. Platform scope only.
pub async fn activate(
    database: &Database,
    scope: &Scope,
    actor: &Actor,
    slug: &TenantSlug,
) -> Result<StatusChange> {
    set_status(
        database,
        scope,
        actor,
        slug,
        TenantStatus::Active,
        "activate a tenant",
        "tenant.activate",
    )
    .await
}

async fn set_status(
    database: &Database,
    scope: &Scope,
    actor: &Actor,
    slug: &TenantSlug,
    status: TenantStatus,
    operation: &'static str,
    action: &'static str,
) -> Result<StatusChange> {
    scope.require_platform(operation)?;
    let mut connection = database.get().await?;
    let transaction = connection.transaction().await?;
    // Locked, so two changes of one tenant's status are serialised and each audit entry names the
    // status it really replaced.
    let row = transaction
        .query_opt(
            &format!("SELECT {COLUMNS} FROM tenants WHERE slug = $1 FOR UPDATE"),
            &[&slug.as_str()],
        )
        .await?
        .ok_or_else(|| Error::TenantNotFound(slug.to_string()))?;
    let mut tenant = tenant_from(&row)?;
    if tenant.status == status {
        return Ok(StatusChange {
            tenant,
            changed: false,
        });
    }
    let previous = tenant.status;
    transaction
        .execute(
            "UPDATE tenants SET status = $2 WHERE id = $1::text::uuid",
            &[&tenant.id.as_str(), &status.as_str()],
        )
        .await?;
    tenant.status = status;
    AuditEntry {
        tenant_id: Some(tenant.id.clone()),
        actor: actor.clone(),
        action,
        target_kind: "tenant",
        target_id: tenant.id.to_string(),
        detail: json!({ "slug": tenant.slug, "from": previous.as_str(), "to": status.as_str() }),
    }
    .record(&transaction)
    .await?;
    transaction.commit().await?;
    tracing::info!(tenant = tenant.slug.as_str(), id = %tenant.id, status = status.as_str(), actor = actor.kind(), "tenant status changed");
    Ok(StatusChange {
        tenant,
        changed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slug_is_a_lowercase_dns_label() {
        for good in [
            "a",
            "0",
            "acme",
            "acme-voice",
            "a1-b2",
            "7up",
            &"a".repeat(SLUG_MAX),
        ] {
            assert!(TenantSlug::parse(good).is_ok(), "{good}");
        }
        assert_eq!(TenantSlug::parse("acme").expect("valid").as_str(), "acme");
    }

    #[test]
    fn a_slug_that_is_not_a_label_is_refused_with_the_reason() {
        assert_eq!(TenantSlug::parse(""), Err(SlugError::Empty));
        assert_eq!(
            TenantSlug::parse(&"a".repeat(SLUG_MAX + 1)),
            Err(SlugError::TooLong)
        );
        for bad in [
            "Acme",
            "ac_me",
            "ac me",
            " acme",
            "acme.example",
            "acmé",
            "a/b",
            "a%20b",
        ] {
            assert_eq!(
                TenantSlug::parse(bad),
                Err(SlugError::Characters),
                "{bad:?}"
            );
        }
        for bad in ["-acme", "acme-", "-"] {
            assert_eq!(TenantSlug::parse(bad), Err(SlugError::Edge), "{bad:?}");
        }
    }

    #[test]
    fn a_name_is_trimmed_free_text() {
        assert_eq!(
            TenantName::parse("  Acme Voice, Ltd.  ")
                .expect("valid")
                .as_str(),
            "Acme Voice, Ltd."
        );
        assert!(TenantName::parse("Société Générale 電話").is_ok());
        assert!(TenantName::parse(&"x".repeat(NAME_MAX)).is_ok());
    }

    #[test]
    fn a_name_that_is_empty_long_or_has_control_characters_is_refused() {
        assert_eq!(TenantName::parse(""), Err(NameError::Empty));
        assert_eq!(TenantName::parse("  \t "), Err(NameError::Empty));
        assert_eq!(
            TenantName::parse(&"x".repeat(NAME_MAX + 1)),
            Err(NameError::TooLong)
        );
        for bad in ["a\nb", "a\u{1b}[31mb", "a\0b"] {
            assert_eq!(
                TenantName::parse(bad),
                Err(NameError::ControlCharacters),
                "{bad:?}"
            );
        }
        // Counted in characters, not bytes: 200 two-byte characters fit.
        assert!(TenantName::parse(&"é".repeat(NAME_MAX)).is_ok());
    }

    #[test]
    fn a_status_round_trips_through_its_stored_text() {
        for status in [TenantStatus::Active, TenantStatus::Suspended] {
            assert_eq!(TenantStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(TenantStatus::parse("deleted"), None);
        assert_eq!(TenantStatus::Suspended.to_string(), "suspended");
    }
}

//! The audit log: every change to how the platform or a tenant is set up, who made it and when.
//!
//! An entry is written in the same transaction as its change ([`AuditEntry::record`] takes the
//! transaction), so a refused change leaves no entry and every entry describes a change that happened.
//! The table is append-only in the database itself (migration 3): nothing here updates or deletes.

use tokio_postgres::GenericClient;

use crate::error::{Error, Result};
use crate::scope::TenantId;

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    /// A person who runs the platform, by their account's id.
    PlatformOperator(String),
    /// A signed-in user of one tenant, by their account's id.
    TenantUser(String),
    /// An API token, by its id (never the token itself).
    ApiToken(String),
    /// The controller itself, acting on its own schedule.
    System,
    /// The `siphon-sbc` command line, run by whoever has the host and its configuration.
    Cli,
}

impl Actor {
    /// The kind, as the database stores it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::PlatformOperator(_) => "platform_operator",
            Self::TenantUser(_) => "tenant_user",
            Self::ApiToken(_) => "api_token",
            Self::System => "system",
            Self::Cli => "cli",
        }
    }

    /// The identifier within the kind. The two actors that are not accounts are named after
    /// themselves.
    pub fn id(&self) -> &str {
        match self {
            Self::PlatformOperator(id) | Self::TenantUser(id) | Self::ApiToken(id) => id,
            Self::System => "system",
            Self::Cli => "cli",
        }
    }
}

/// One entry to append to the log.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEntry {
    /// The tenant the change belongs to; `None` for a platform-level action.
    pub tenant_id: Option<TenantId>,
    pub actor: Actor,
    /// A dotted verb: `tenant.create`. See [`is_valid_action`].
    pub action: &'static str,
    /// What kind of thing was changed (`tenant`), and which one.
    pub target_kind: &'static str,
    pub target_id: String,
    /// Whatever else is worth reading back later. Never a secret.
    pub detail: serde_json::Value,
}

/// Whether `action` is a dotted verb the log accepts: two or more lowercase segments joined by `.`,
/// each starting with a letter. The same rule as the table's check, so a bad action is refused here
/// with a name rather than as a constraint violation.
pub fn is_valid_action(action: &str) -> bool {
    let mut segments = 0;
    for segment in action.split('.') {
        let mut characters = segment.chars();
        let valid = characters
            .next()
            .is_some_and(|first| first.is_ascii_lowercase())
            && characters.all(|character| {
                character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
            });
        if !valid {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

impl AuditEntry {
    /// Append this entry through `client`, which should be the transaction that makes the change.
    pub async fn record(&self, client: &impl GenericClient) -> Result<()> {
        if !is_valid_action(self.action) {
            return Err(Error::InvalidAuditAction(self.action.to_owned()));
        }
        let tenant = self.tenant_id.as_ref().map(TenantId::as_str);
        client
            .execute(
                "INSERT INTO audit_log
                     (tenant_id, actor_kind, actor_id, action, target_kind, target_id, detail)
                 VALUES ($1::text::uuid, $2, $3, $4, $5, $6, $7::text::jsonb)",
                &[
                    &tenant,
                    &self.actor.kind(),
                    &self.actor.id(),
                    &self.action,
                    &self.target_kind,
                    &self.target_id,
                    &self.detail.to_string(),
                ],
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_actor_is_stored_as_its_kind_and_id() {
        let cases = [
            (
                Actor::PlatformOperator("op-1".into()),
                "platform_operator",
                "op-1",
            ),
            (Actor::TenantUser("u-2".into()), "tenant_user", "u-2"),
            (Actor::ApiToken("t-3".into()), "api_token", "t-3"),
            (Actor::System, "system", "system"),
            (Actor::Cli, "cli", "cli"),
        ];
        for (actor, kind, id) in cases {
            assert_eq!((actor.kind(), actor.id()), (kind, id));
        }
    }

    #[test]
    fn an_action_is_a_dotted_lowercase_verb() {
        for good in [
            "tenant.create",
            "tenant.suspend",
            "carrier.rate_deck.publish",
        ] {
            assert!(is_valid_action(good), "{good}");
        }
        for bad in [
            "",
            "tenant",
            "tenant.",
            ".create",
            "tenant..create",
            "Tenant.create",
            "tenant.create now",
            "tenant.1st",
            "tenant-create",
        ] {
            assert!(!is_valid_action(bad), "{bad:?}");
        }
    }
}

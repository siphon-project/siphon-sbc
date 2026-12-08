//! What a caller may see: the scope every tenant-aware function runs under.
//!
//! The API and the command line decide a [`Scope`] once, from how the caller authenticated, and hand
//! it to the functions that touch tenant data. Those functions check it themselves, so a missing check
//! in a caller is a refusal here, not a leak.
//!
//! There is deliberately no customer scope yet: it needs a customer to scope to, and customers (with
//! their table) arrive after tenancy. The variant is added with the table, so nothing refers to a
//! customer that does not exist.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// A tenant's identifier: a UUID in its lowercase hyphenated form (`8-4-4-4-12` hex digits).
///
/// The text is validated and kept as text, and SQL casts it (`$1::text::uuid`), so an identifier that
/// reaches a query is always well formed and the crate needs no UUID library. A tenant's id is what
/// every `tenant_id` column holds and what a [`Scope::Tenant`] is made from; it is never derived from
/// anything a request supplies without being looked up first.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TenantId(String);

/// Why a tenant id was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "a tenant id is a UUID: 32 hexadecimal digits in groups of 8-4-4-4-12 separated by hyphens"
)]
pub struct TenantIdError;

impl TenantId {
    /// `text` as a tenant id, folded to lowercase, if it is a UUID.
    pub fn parse(text: &str) -> std::result::Result<Self, TenantIdError> {
        let well_formed = text.len() == 36
            && text.bytes().enumerate().all(|(position, byte)| {
                if matches!(position, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            });
        if !well_formed {
            return Err(TenantIdError);
        }
        Ok(Self(text.to_ascii_lowercase()))
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TenantId {
    type Error = TenantIdError;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<TenantId> for String {
    fn from(value: TenantId) -> Self {
        value.0
    }
}

impl std::fmt::Display for TenantId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What a caller may see and do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The platform's operators: every tenant, and the platform's own records.
    Platform,
    /// One tenant: that tenant's records and nothing else.
    Tenant(TenantId),
}

impl Scope {
    /// The tenant this scope is confined to; `None` for the platform, which is confined to none.
    pub fn tenant_id(&self) -> Option<&TenantId> {
        match self {
            Self::Platform => None,
            Self::Tenant(tenant) => Some(tenant),
        }
    }

    /// Whether this scope may see `tenant`'s records: the platform may see every tenant's, a tenant
    /// scope only its own.
    pub fn may_see(&self, tenant: &TenantId) -> bool {
        match self {
            Self::Platform => true,
            Self::Tenant(own) => own == tenant,
        }
    }

    /// Refuse unless this is the platform scope. `operation` says what was attempted, for the error.
    pub fn require_platform(&self, operation: &'static str) -> Result<()> {
        match self {
            Self::Platform => Ok(()),
            Self::Tenant(_) => Err(self.refused(operation)),
        }
    }

    /// Refuse unless this scope may see `tenant`'s records.
    pub fn require_sees(&self, tenant: &TenantId, operation: &'static str) -> Result<()> {
        if self.may_see(tenant) {
            Ok(())
        } else {
            Err(self.refused(operation))
        }
    }

    fn refused(&self, operation: &'static str) -> Error {
        Error::ScopeRefused {
            operation,
            scope: self.clone(),
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Platform => formatter.write_str("the platform scope"),
            Self::Tenant(tenant) => write!(formatter, "the scope of tenant {tenant}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "0b1c2d3e-4f50-4162-8374-859696a7b8c9";
    const SECOND: &str = "c9b8a796-9685-4473-9261-503f4e3d2c1b";

    fn tenant(text: &str) -> TenantId {
        TenantId::parse(text).expect("a tenant id")
    }

    #[test]
    fn a_tenant_id_is_a_uuid_folded_to_lowercase() {
        assert_eq!(tenant(FIRST).as_str(), FIRST);
        assert_eq!(
            tenant("0B1C2D3E-4F50-4162-8374-859696A7B8C9").as_str(),
            FIRST
        );
        assert_eq!(tenant(FIRST).to_string(), FIRST);
    }

    #[test]
    fn what_is_not_a_uuid_is_refused() {
        for bad in [
            "",
            "tenant-one",
            "0b1c2d3e4f5041628374859696a7b8c9",
            "0b1c2d3e-4f50-4162-8374-859696a7b8c",
            "0b1c2d3e-4f50-4162-8374-859696a7b8c90",
            "0b1c2d3e-4f50-4162-8374-859696a7b8cg",
            "0b1c2d3e_4f50_4162_8374_859696a7b8c9",
            "0b1c2d3e-4f50-4162-8374-859696a7b8c9' OR '1'='1",
        ] {
            assert_eq!(TenantId::parse(bad), Err(TenantIdError), "{bad:?}");
        }
    }

    #[test]
    fn a_tenant_id_deserialises_through_the_same_check() {
        let parsed: TenantId = serde_json::from_str(&format!("\"{FIRST}\"")).expect("valid");
        assert_eq!(parsed, tenant(FIRST));
        assert!(serde_json::from_str::<TenantId>("\"nope\"").is_err());
    }

    #[test]
    fn the_platform_sees_every_tenant_and_a_tenant_only_itself() {
        let first = tenant(FIRST);
        let second = tenant(SECOND);
        assert!(Scope::Platform.may_see(&first));
        assert!(Scope::Platform.may_see(&second));
        assert!(Scope::Tenant(first.clone()).may_see(&first));
        assert!(!Scope::Tenant(first.clone()).may_see(&second));
        assert_eq!(Scope::Platform.tenant_id(), None);
        assert_eq!(Scope::Tenant(first.clone()).tenant_id(), Some(&first));
    }

    #[test]
    fn only_the_platform_passes_the_platform_requirement() {
        assert!(Scope::Platform.require_platform("list").is_ok());
        let error = Scope::Tenant(tenant(FIRST))
            .require_platform("list tenants")
            .expect_err("a tenant scope");
        assert!(
            matches!(
                error,
                Error::ScopeRefused {
                    operation: "list tenants",
                    ..
                }
            ),
            "{error}"
        );
        assert!(error.to_string().contains("list tenants"), "{error}");
    }
}

//! The registry of running siphon-sbc processes, and which nodes are members right now.
//!
//! Each process registers when it starts, refreshes its row while it runs and removes it when it
//! stops. During a rolling upgrade this is how the new release knows an older one is still running
//! (and which schema it needs): the migration gate in [`crate::migrate`] reads it, and so does any
//! view of the running nodes, through [`live`], the one place membership is read.

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::error::{Error, Result};
use crate::migrate::INSTANCE_LIVENESS;

/// How often a running process refreshes its registration. Well inside [`INSTANCE_LIVENESS`], so a
/// missed beat or two does not make it look gone.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

/// The longest a node id may be: a DNS label's length, so a hostname-shaped id (a pod name, say)
/// always fits.
pub const NODE_ID_MAX: usize = 63;

/// Which siphon-sbc node a process is.
///
/// There is deliberately no default. Two nodes on one database must have distinct ids, and a default
/// would let a forgotten setting make them share one; a hostname default would change every time a
/// pod is recreated. On Kubernetes a StatefulSet's pod name is stable and unique, which is what the
/// configuration should be given.
///
/// ASCII letters, digits, `.`, `_` and `-`, starting with a letter or a digit, at most [`NODE_ID_MAX`]
/// characters. That keeps it safe in a YAML file handed to a siphon-sip node (no `${`, no quoting) and
/// in a log line, and refuses an unexpanded `${HOSTNAME}` placeholder instead of registering it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NodeId(String);

/// Why a node id was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NodeIdError {
    #[error("a node id cannot be empty")]
    Empty,
    #[error("a node id may have at most {NODE_ID_MAX} characters")]
    TooLong,
    #[error(
        "a node id may hold only ASCII letters, digits, '.', '_' and '-', and must start with a letter or a digit"
    )]
    Characters,
}

impl NodeId {
    /// `text`, trimmed, if it is a usable node id.
    pub fn parse(text: &str) -> std::result::Result<Self, NodeIdError> {
        let text = text.trim();
        let mut characters = text.chars();
        let Some(first) = characters.next() else {
            return Err(NodeIdError::Empty);
        };
        if text.len() > NODE_ID_MAX {
            return Err(NodeIdError::TooLong);
        }
        if !first.is_ascii_alphanumeric()
            || !characters.all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
            })
        {
            return Err(NodeIdError::Characters);
        }
        Ok(Self(text.to_owned()))
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for NodeId {
    type Error = NodeIdError;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<NodeId> for String {
    fn from(value: NodeId) -> Self {
        value.0
    }
}

impl std::fmt::Display for NodeId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A running process as the registry records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Instance {
    pub id: String,
    /// The node it runs as. Two rows share one only while a node restarts or upgrades in place.
    pub node_id: String,
    /// The release that is running, as it names itself.
    pub release: String,
    /// The schema version the release was built against: the newest migration it knows.
    pub schema_version: i32,
    pub started_at: jiff::Timestamp,
    /// When the database last saw this process beat, by the database's clock.
    pub heartbeat_at: jiff::Timestamp,
}

/// This process's registration: its own row and the node it registered as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub id: String,
    pub node: NodeId,
}

/// Register this process as `node`, running `release`, built against `schema_version`.
pub async fn register(
    database: &Database,
    node: &NodeId,
    release: &str,
    schema_version: i32,
) -> Result<Registration> {
    let connection = database.get().await?;
    let row = connection
        .query_one(
            "INSERT INTO instances (node_id, release, schema_version)
             VALUES ($1, $2, $3)
             RETURNING id::text",
            &[&node.as_str(), &release, &schema_version],
        )
        .await?;
    Ok(Registration {
        id: row.get(0),
        node: node.clone(),
    })
}

/// Refresh this process's registration. A row that is gone (removed by hand, or pruned after a long
/// stall) is put back, so the registry never loses a process that is still running.
pub async fn heartbeat(
    database: &Database,
    registration: &Registration,
    release: &str,
    schema_version: i32,
) -> Result<()> {
    let connection = database.get().await?;
    connection
        .execute(
            "INSERT INTO instances (id, node_id, release, schema_version)
             VALUES ($1::text::uuid, $2, $3, $4)
             ON CONFLICT (id) DO UPDATE SET heartbeat_at = now()",
            &[
                &registration.id,
                &registration.node.as_str(),
                &release,
                &schema_version,
            ],
        )
        .await?;
    // Rows of processes that crashed without deregistering age out here, so the table does not grow
    // by one row per crash. A day is far past any liveness window.
    connection
        .execute(
            "DELETE FROM instances WHERE heartbeat_at < now() - interval '1 day'",
            &[],
        )
        .await?;
    Ok(())
}

/// Remove this process's registration, on a clean shutdown.
pub async fn deregister(database: &Database, registration: &Registration) -> Result<()> {
    let connection = database.get().await?;
    connection
        .execute(
            "DELETE FROM instances WHERE id = $1::text::uuid",
            &[&registration.id],
        )
        .await?;
    Ok(())
}

/// The SQL condition that the `instances` row aliased `table` is a member: its heartbeat was seen
/// within [`INSTANCE_LIVENESS`] by the database's clock. [`live`] and the migration gate both read
/// membership through it, so a process is a member by one rule whoever asks. The clock is the
/// database's, never a node's own, so two nodes whose clocks disagree still agree on who is live.
pub fn is_live(table: &str) -> String {
    format!(
        "{table}.heartbeat_at > now() - interval '{} seconds'",
        INSTANCE_LIVENESS.as_secs()
    )
}

/// The members: every process whose heartbeat the database saw within [`INSTANCE_LIVENESS`], oldest
/// schema first.
pub async fn live(database: &Database) -> Result<Vec<Instance>> {
    let connection = database.get().await?;
    let rows = connection
        .query(
            &format!(
                "SELECT instances.id::text, instances.node_id, instances.release,
                        instances.schema_version, instances.started_at, instances.heartbeat_at
                 FROM instances
                 WHERE {}
                 ORDER BY instances.schema_version, instances.started_at",
                is_live("instances")
            ),
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(Instance {
                id: row.get(0),
                node_id: row.get(1),
                release: row.get(2),
                schema_version: row.get(3),
                started_at: timestamp("an instance's start", row.get::<_, SystemTime>(4))?,
                heartbeat_at: timestamp("an instance's heartbeat", row.get::<_, SystemTime>(5))?,
            })
        })
        .collect()
}

pub(crate) fn timestamp(what: &'static str, time: SystemTime) -> Result<jiff::Timestamp> {
    jiff::Timestamp::try_from(time).map_err(|error| Error::Corrupt {
        what,
        reason: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_id_is_trimmed_and_takes_hostname_shaped_names() {
        assert_eq!(
            NodeId::parse("  sbc-node-2 ").expect("valid").as_str(),
            "sbc-node-2"
        );
        assert!(NodeId::parse("node_a.example").is_ok());
        assert!(NodeId::parse("7f3c9a2b1d04").is_ok());
        assert!(NodeId::parse("siphon-sbc-0").is_ok());
        assert!(NodeId::parse(&"a".repeat(NODE_ID_MAX)).is_ok());
    }

    #[test]
    fn a_node_id_that_could_not_be_written_safely_is_refused() {
        assert_eq!(NodeId::parse("   "), Err(NodeIdError::Empty));
        assert_eq!(
            NodeId::parse(&"a".repeat(NODE_ID_MAX + 1)),
            Err(NodeIdError::TooLong)
        );
        for bad in [
            "-node",
            ".node",
            "node one",
            "node${HOME}",
            "${HOSTNAME}",
            "nöde",
            "node:1",
            "a/b",
        ] {
            assert_eq!(
                NodeId::parse(bad),
                Err(NodeIdError::Characters),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn a_node_id_deserialises_through_the_same_check() {
        let parsed: NodeId = serde_json::from_str("\"node-b\"").expect("valid");
        assert_eq!(parsed.as_str(), "node-b");
        assert!(serde_json::from_str::<NodeId>("\"bad id\"").is_err());
        assert_eq!(
            serde_json::to_string(&parsed).expect("serialise"),
            "\"node-b\""
        );
        assert_eq!(parsed.to_string(), "node-b");
    }

    #[test]
    fn a_beat_or_two_may_be_missed_before_a_process_looks_gone() {
        assert!(HEARTBEAT_EVERY * 2 < INSTANCE_LIVENESS);
    }

    #[test]
    fn liveness_is_the_database_clock_against_the_last_beat() {
        let condition = is_live("member");
        assert!(condition.starts_with("member.heartbeat_at > now()"));
        assert!(
            condition.contains(&format!("'{} seconds'", INSTANCE_LIVENESS.as_secs())),
            "{condition}"
        );
    }

    #[test]
    fn a_stored_time_becomes_a_timestamp() {
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let stamp = timestamp("a test time", time).expect("in range");
        assert_eq!(stamp.as_second(), 1_700_000_000);
    }
}

//! Process configuration: where to listen, which database to use and which node this process is.
//!
//! Everything about the tenants, their numbers and their routing lives in the database and is edited
//! through the API. This is only what the process needs before it can reach the database. It is one
//! YAML file, which is how a Kubernetes `ConfigMap` mounts it; secrets (the database password, the CA
//! bundle) are never in it, only the paths of the files a `Secret` mounts.
//!
//! The environment variable `SIPHON_SBC_NODE_ID`, when set, replaces `node.id`.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{Error, Result};
use crate::instances::NodeId;

/// Where siphon-sbc listens when nothing says otherwise: loopback, so a bare binary is not reachable
/// from the network until someone decides it should be.
pub const DEFAULT_LISTEN: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
/// The database a bare binary connects to when nothing says otherwise.
pub const DEFAULT_DATABASE_URL: &str = "postgresql://siphon_sbc@localhost:5432/siphon_sbc";
/// How many Postgres connections the process keeps at most.
pub const DEFAULT_POOL_SIZE: usize = 16;
/// The environment variable that, when set, replaces `node.id`. In Kubernetes the chart sets it from
/// the pod name, so every replica shares one `ConfigMap` and still has an id of its own.
pub const NODE_ID_VARIABLE: &str = "SIPHON_SBC_NODE_ID";

/// How the configuration file is parsed.
///
/// YAML 1.2, as the parser reads it by default, with two of its YAML 1.1 conveniences turned off so a
/// file means what it says: only `true` and `false` are booleans (`yes`, `no`, `on` and `off` are
/// refused where a boolean is wanted rather than read as one), and `<<` is an ordinary key, so a merge
/// key is refused as an unknown field instead of being expanded. Duplicate keys and more than one
/// document are refused.
fn yaml_options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        strict_booleans: true,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        duplicate_keys: serde_saphyr::DuplicateKeyPolicy::Error,
    }
}

/// A YAML document that could not be read as what it should hold: where in it, by key path and by line
/// and column, and why.
#[derive(Debug)]
pub struct YamlError {
    /// The key path the error is about, such as `database.pool_size`, or `None` for the document
    /// itself (a syntax error, or a document that is not a mapping).
    pub key: Option<String>,
    /// The parser's error, which carries the line and column and the offending line.
    pub source: Box<serde_saphyr::Error>,
}

impl std::fmt::Display for YamlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.key {
            Some(key) => write!(formatter, "{key}: {}", self.source),
            None => write!(formatter, "{}", self.source),
        }
    }
}

impl std::error::Error for YamlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Read `text` as a `T`, parsed as [`yaml_options`] says, naming the key path of any error.
fn from_yaml<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, YamlError> {
    let mut key = None;
    serde_saphyr::with_deserializer_from_str_with_options(text, yaml_options(), |deserializer| {
        serde_path_to_error::deserialize(deserializer).map_err(|error| {
            // A key the path cannot spell is left out rather than shown as `?`: the segments before it
            // still say where to look.
            let segments: Vec<String> = error
                .path()
                .iter()
                .filter(|segment| !matches!(segment, serde_path_to_error::Segment::Unknown))
                .map(ToString::to_string)
                .collect();
            if !segments.is_empty() {
                key = Some(segments.join("."));
            }
            // The parser's own error, so it still gets the line, the column and the snippet.
            error.into_inner()
        })
    })
    .map_err(|source| YamlError {
        key,
        source: Box::new(source),
    })
}

/// The process configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// How to reach Postgres.
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Where the HTTP server (the API) listens.
    #[serde(default)]
    pub http: HttpConfig,
    /// Which node this process is. Required: there is no sensible default, since two nodes on one
    /// database must never share an id.
    pub node: NodeConfig,
}

/// The file as written: the same as [`Config`], except that the node may be left out when the
/// environment names it ([`NODE_ID_VARIABLE`]).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    database: DatabaseConfig,
    #[serde(default)]
    http: HttpConfig,
    #[serde(default)]
    node: Option<NodeConfig>,
}

/// Where the HTTP server listens.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    /// Address and port of the HTTP server.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN,
        }
    }
}

/// Which node this process is.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// The node id, registered in the instance registry ([`crate::instances`]). It is validated while
    /// the file is read, so a value that is not a [`NodeId`] (`node ${HOSTNAME}`, an unexpanded
    /// placeholder, among them) stops startup naming `node.id`.
    pub id: NodeId,
}

/// How to reach Postgres.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// A `postgresql://` URL. It may carry the password, but `password_file` is preferred. For a
    /// highly available server give the host list and `target_session_attrs=read-write`, and see
    /// [`crate::db`] for what the pool does through a failover.
    #[serde(default = "default_database_url")]
    pub url: String,
    /// A file holding the password, as a secrets volume provides it.
    #[serde(default)]
    pub password_file: Option<PathBuf>,
    /// How many connections the pool opens at most.
    #[serde(default = "default_pool_size")]
    pub pool_size: usize,
    /// A PEM file of the certificates a database's certificate is verified against, for a URL with
    /// `sslmode=require` ([`crate::db`]); without one, the compiled-in web roots.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: default_database_url(),
            password_file: None,
            pool_size: DEFAULT_POOL_SIZE,
            ca_file: None,
        }
    }
}

fn default_listen() -> SocketAddr {
    DEFAULT_LISTEN
}

fn default_database_url() -> String {
    DEFAULT_DATABASE_URL.to_owned()
}

fn default_pool_size() -> usize {
    DEFAULT_POOL_SIZE
}

impl Config {
    /// Read the configuration file at `path`, with [`NODE_ID_VARIABLE`] from the process environment
    /// overriding `node.id` when it is set.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with(path, |name| std::env::var(name).ok())
    }

    /// [`Config::load`] with the environment passed in as a lookup, so it can be tested without
    /// touching the process environment.
    pub fn load_with(path: &Path, environment: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::ConfigRead {
            path: path.to_owned(),
            source,
        })?;
        let file: FileConfig = from_yaml(&text).map_err(|source| Error::ConfigFile {
            path: path.to_owned(),
            source,
        })?;
        Self::assemble(file, &environment)
    }

    /// Read the configuration from `text`: what [`Config::load`] does after reading the file, without
    /// the environment. An error names the key it is about.
    ///
    /// ```
    /// use siphon_sbc_core::config::Config;
    ///
    /// let config = Config::parse("node:\n  id: sbc-0\n")?;
    /// assert_eq!(config.node.id.as_str(), "sbc-0");
    ///
    /// let error = Config::parse("node:\n  id: \"sbc ${POD}\"\n").unwrap_err();
    /// assert!(error.to_string().contains("node.id"));
    /// # Ok::<(), siphon_sbc_core::error::Error>(())
    /// ```
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_with(text, |_| None)
    }

    /// [`Config::parse`] with an environment lookup: [`NODE_ID_VARIABLE`], when it returns a value,
    /// replaces `node.id`, and then the file need not have a node at all.
    pub fn parse_with(text: &str, environment: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let file: FileConfig = from_yaml(text).map_err(Error::ConfigParse)?;
        Self::assemble(file, &environment)
    }

    fn assemble(file: FileConfig, environment: &dyn Fn(&str) -> Option<String>) -> Result<Self> {
        let node = match environment(NODE_ID_VARIABLE) {
            Some(value) => NodeConfig {
                id: NodeId::parse(&value).map_err(|error| {
                    Error::ConfigInvalid(format!("{NODE_ID_VARIABLE}: {error}"))
                })?,
            },
            None => file.node.ok_or_else(|| {
                Error::ConfigInvalid(format!(
                    "node.id is required: set it in the file or in {NODE_ID_VARIABLE}"
                ))
            })?,
        };
        let config = Self {
            database: file.database,
            http: file.http,
            node,
        };
        config.check()?;
        Ok(config)
    }

    /// Refuse a value that parsed but could not work.
    fn check(&self) -> Result<()> {
        if self.database.pool_size == 0 {
            return Err(Error::ConfigInvalid(
                "database.pool_size must be at least 1".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = "node:\n  id: sbc-0\n";

    #[test]
    fn only_the_node_is_required_and_everything_else_defaults() {
        let config = Config::parse(MINIMAL).expect("config");
        assert_eq!(config.node.id.as_str(), "sbc-0");
        assert_eq!(config.http.listen, DEFAULT_LISTEN);
        assert_eq!(config.database, DatabaseConfig::default());
        assert_eq!(config.database.url, DEFAULT_DATABASE_URL);
        assert_eq!(config.database.pool_size, DEFAULT_POOL_SIZE);
        // The negative: without the node there is no configuration.
        let error = Config::parse("http:\n  listen: 127.0.0.1:9090\n").expect_err("no node");
        assert!(error.to_string().contains("node"), "{error}");
    }

    #[test]
    fn every_setting_is_read() {
        let config = Config::parse(
            "database:\n  url: postgresql://a@db-1,db-2/a?sslmode=require&target_session_attrs=read-write\n  password_file: /run/secrets/db\n  pool_size: 4\n  ca_file: /run/secrets/ca.crt\nhttp:\n  listen: 0.0.0.0:9000\nnode:\n  id: sbc-b.example\n",
        )
        .expect("config");
        assert_eq!(
            config.database.url,
            "postgresql://a@db-1,db-2/a?sslmode=require&target_session_attrs=read-write"
        );
        assert_eq!(
            config.database.password_file,
            Some(PathBuf::from("/run/secrets/db"))
        );
        assert_eq!(config.database.pool_size, 4);
        assert_eq!(
            config.database.ca_file,
            Some(PathBuf::from("/run/secrets/ca.crt"))
        );
        assert_eq!(config.http.listen, "0.0.0.0:9000".parse().expect("address"));
        assert_eq!(config.node.id.as_str(), "sbc-b.example");
    }

    #[test]
    fn a_node_id_with_a_placeholder_is_refused_naming_its_key() {
        for bad in ["node ${HOSTNAME}", "${HOSTNAME}", "sbc-${POD}"] {
            let error = Config::parse(&format!("node:\n  id: \"{bad}\"\n")).expect_err("refused");
            assert!(error.to_string().contains("node.id"), "{bad}: {error}");
        }
        // The positive control: the same key with a plain id is read.
        assert!(Config::parse("node:\n  id: \"sbc-0\"\n").is_ok());
    }

    #[test]
    fn a_pool_of_no_connections_is_refused() {
        let error = Config::parse("database:\n  pool_size: 0\nnode:\n  id: sbc-0\n")
            .expect_err("no connections");
        assert!(matches!(error, Error::ConfigInvalid(_)), "{error}");
        assert!(error.to_string().contains("database.pool_size"), "{error}");
        assert!(Config::parse("database:\n  pool_size: 1\nnode:\n  id: sbc-0\n").is_ok());
    }

    #[test]
    fn an_unknown_key_is_refused() {
        for text in [
            "node:\n  id: sbc-0\nlisten: 127.0.0.1:9090\n",
            "node:\n  id: sbc-0\nhttp:\n  port: 9090\n",
            "node:\n  id: sbc-0\ndatabase:\n  admin_url: postgresql://a@db/a\n",
        ] {
            assert!(Config::parse(text).is_err(), "{text:?} was taken");
        }
        assert!(Config::parse(MINIMAL).is_ok());
    }

    #[test]
    fn a_bad_value_is_reported_by_its_key_path_and_its_line() {
        let directory = std::env::temp_dir().join(format!(
            "siphon-sbc-config-{}",
            crate::random::random_hex(6).expect("random")
        ));
        std::fs::create_dir_all(&directory).expect("temp dir");
        let path = directory.join("siphon-sbc.yaml");
        std::fs::write(
            &path,
            "database:\n  url: postgresql://a@db/a\n  pool_size: many\nnode:\n  id: sbc-0\n",
        )
        .expect("write");
        let error = Config::load(&path).expect_err("not a number");
        assert!(matches!(error, Error::ConfigFile { .. }), "{error}");
        let message = error.to_string();
        assert!(message.contains("database.pool_size"), "{message}");
        assert!(message.contains("line 3"), "{message}");
        assert!(message.contains("siphon-sbc.yaml"), "{message}");
        // The positive control: the same file with a number there is read.
        std::fs::write(
            &path,
            "database:\n  url: postgresql://a@db/a\n  pool_size: 4\nnode:\n  id: sbc-0\n",
        )
        .expect("write");
        assert_eq!(Config::load(&path).expect("load").database.pool_size, 4);
        std::fs::remove_dir_all(&directory).expect("cleanup");
    }

    #[test]
    fn a_missing_file_is_a_read_error_naming_it() {
        let path = std::env::temp_dir().join("siphon-sbc-no-such-config.yaml");
        let error = Config::load(&path).expect_err("missing");
        assert!(matches!(error, Error::ConfigRead { .. }), "{error}");
        assert!(error.to_string().contains("siphon-sbc-no-such-config"));
    }

    #[test]
    fn a_merge_key_a_repeated_key_or_a_second_document_is_refused() {
        for text in [
            "database:\n  <<: {url: postgresql://a@db/a}\n  pool_size: 2\nnode:\n  id: sbc-0\n",
            "node:\n  id: sbc-0\nnode:\n  id: sbc-1\n",
            "node:\n  id: sbc-0\n---\nnode:\n  id: sbc-1\n",
        ] {
            assert!(
                matches!(Config::parse(text), Err(Error::ConfigParse(_))),
                "{text:?} was taken"
            );
        }
        // The positive control: the same settings written once, in one document, are read.
        let config = Config::parse(
            "database:\n  url: postgresql://a@db/a\n  pool_size: 2\nnode:\n  id: sbc-0\n",
        )
        .expect("config");
        assert_eq!(config.database.url, "postgresql://a@db/a");
        assert_eq!(config.database.pool_size, 2);
    }

    #[test]
    fn the_environment_overrides_the_node_id() {
        let environment = |name: &str| (name == NODE_ID_VARIABLE).then(|| "sbc-pod-1".to_owned());
        // Over a node in the file.
        let config = Config::parse_with(MINIMAL, environment).expect("config");
        assert_eq!(config.node.id.as_str(), "sbc-pod-1");
        // And in place of one: the file need not name a node at all.
        let config =
            Config::parse_with("http:\n  listen: 0.0.0.0:9000\n", environment).expect("config");
        assert_eq!(config.node.id.as_str(), "sbc-pod-1");
        // Positive control: with the variable unset the file's node is read.
        let config = Config::parse_with(MINIMAL, |_| None).expect("config");
        assert_eq!(config.node.id.as_str(), "sbc-0");
        // Negative: neither the file nor the environment has one.
        let error =
            Config::parse_with("http:\n  listen: 0.0.0.0:9000\n", |_| None).expect_err("no node");
        assert!(error.to_string().contains("node.id"), "{error}");
        assert!(error.to_string().contains(NODE_ID_VARIABLE), "{error}");
    }

    #[test]
    fn a_bad_node_id_in_the_environment_is_refused_naming_the_variable() {
        for bad in ["", "sbc ${POD}", "${HOSTNAME}"] {
            let error = Config::parse_with(MINIMAL, |_| Some(bad.to_owned())).expect_err("refused");
            assert!(matches!(error, Error::ConfigInvalid(_)), "{bad:?}: {error}");
            assert!(
                error.to_string().contains(NODE_ID_VARIABLE),
                "{bad:?}: {error}"
            );
        }
    }

    #[test]
    fn load_reads_the_environment_through_its_lookup() {
        let path = std::env::temp_dir().join(format!(
            "siphon-sbc-config-env-{}.yaml",
            crate::random::random_hex(6).expect("random")
        ));
        std::fs::write(&path, "http:\n  listen: 0.0.0.0:9000\n").expect("write");
        let error = Config::load_with(&path, |_| None).expect_err("no node");
        assert!(error.to_string().contains(NODE_ID_VARIABLE), "{error}");
        let config = Config::load_with(&path, |_| Some("sbc-pod-2".to_owned())).expect("load");
        assert_eq!(config.node.id.as_str(), "sbc-pod-2");
        std::fs::remove_file(&path).expect("cleanup");
    }
}

# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Kubernetes deployment: a `Dockerfile` (distroless, non-root), a Helm chart in `deploy/helm/siphon-sbc`
  (Deployment, migration hook Job, PodDisruptionBudget, NetworkPolicy, optional CloudNativePG cluster
  or an external database) and `docs/deploy.md`. CI lints and renders the chart and builds the image.
- `SIPHON_SBC_NODE_ID` overrides `node.id`, and then `node` may be left out of the file, so every
  replica can share one ConfigMap and take its id from its pod name. A bad value is refused naming the
  variable.
- Workspace scaffold: the `siphon-sbc` binary, the API, the core storage crate and the pure routing
  crate, with CI (format, file size, clippy, tests against Postgres, docs, minimum Rust, cargo-deny,
  SBOM, repository hygiene, weekly advisories).
- `siphon-sbc serve`, `migrate` and `check-config`, configured from one YAML file whose errors name
  the key at fault. Logs are JSON lines; `SIGTERM` finishes requests in flight and leaves the
  instance registry.
- A Postgres pool written for a primary with hot standbys: TLS verified like `verify-full` with
  `sslmode=require`, and a statement a failover interrupts retried once on a fresh connection, only
  where retrying cannot apply a write twice.
- Schema migrations for rolling upgrades: embedded, numbered, one transaction each under an advisory
  lock, refusing a database migrated past this release and refusing a migration a running older
  release could not survive. The instance registry the second check reads is the first migration.
- `GET /health` (liveness, independent of the database) and `GET /ready` (the database answers and
  its schema is this release's), with errors as `{"error": {"code", "message"}}`.
- Longest-prefix lookup over validated E.164 digit prefixes, the key every rate deck and routing plan
  is looked up by.

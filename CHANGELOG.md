# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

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
- Tenancy: `tenants` (slug as a lowercase DNS label, display name, `active` or `suspended`) and an
  append-only `audit_log` (a trigger refuses UPDATE, DELETE and TRUNCATE), both expanding migrations.
  Later tenant tables reference each other through `(tenant_id, id)` composite keys, so a row can never
  point at another tenant's data. Tenant functions run under a `Scope` and refuse with a typed error
  what it may not do; every change writes its audit entry in the same transaction.
- `siphon-sbc tenant create | list | suspend | activate`, run as the command line in the platform scope.
- Longest-prefix lookup over validated E.164 digit prefixes, the key every rate deck and routing plan
  is looked up by.

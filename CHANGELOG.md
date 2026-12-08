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
- Longest-prefix lookup over validated E.164 digit prefixes, the key every rate deck and routing plan
  is looked up by.
- The least-cost routing decision in `siphon-sbc-routing`: integer micro-unit money, rates with
  billing increments, dated rate decks (a future-only prefix does not shadow a shorter one), and
  `decide` with least-cost, priority and weighted ordering, a per-minute margin guard and
  per-carrier drop reasons. Refusals carry a Q.850 cause and its RFC 3398 SIP status (a call with no
  profitable route is cause 41, 503).

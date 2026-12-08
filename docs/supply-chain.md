# Supply chain

Adding a dependency is a security decision, not a convenience.

- **Every crate is justified where it is declared.** `[workspace.dependencies]` in the root
  `Cargo.toml` is the only place versions are set, and each entry is either already in siphon-sip's
  dependency graph or approved with its reason written beside it.
- **std first.** A small helper in this repository is preferred to a new edge in the graph.
- **cargo-deny is the gate.** Bans, licences and sources are checked on every pull request; RustSec
  advisories run weekly and whenever the dependency set changes (`deny.toml`, `.github/workflows`).
- **Licences stay permissive** (the allow-list in `deny.toml`); crates come from crates.io only.
- **A bill of materials** for the crate graph (SPDX and CycloneDX) is built on every CI run.
- **Actions are pinned to full commit SHAs**, checked by the hygiene workflow, and the workflows run
  with read-only tokens.
- **Dependabot** offers minor and patch updates weekly after a seven-day cooldown, never majors. Each
  update is read before it is merged, not merged on green CI alone.

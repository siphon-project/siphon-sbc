# Security Policy

## Reporting a vulnerability

**Please do not report security vulnerabilities through public GitHub issues, discussions, or pull
requests.**

Report privately through GitHub
[private vulnerability reporting](https://github.com/siphon-project/siphon-sbc/security/advisories/new):
the **"Report a vulnerability"** button on the repository's **Security** tab.

Please include enough detail to reproduce: affected version or commit, a description of the issue and
its impact, and a proof of concept or steps to trigger it where possible.

## What to expect

- **Acknowledgement** of your report within a few business days.
- An assessment and, for confirmed issues, a **coordinated-disclosure timeline**.
- Credit in the release notes and advisory when a fix ships, unless you prefer to remain anonymous.

## Supported versions

siphon-sbc is pre-release. Security fixes ship in the latest commit on `main` until the first tagged
release.

## Design commitments

These hold from the first release and a change to any of them is a security change:

- **Tenants are isolated in the database, not only in the API.** Every tenant row carries its tenant,
  and references between rows include it, so a row cannot point at another tenant's data.
- **No secret is stored in the clear.** Credentials siphon-sbc holds for others (carrier passwords,
  receiver tokens) are sealed at rest; SIP digest credentials are kept only as HA1 hashes.
- **siphon-sip reads only what it needs.** Its database role can read the credential view and nothing
  else, and the HTTP seams it calls are authenticated.
- **Lawful intercept stays out of siphon-sbc's data.** Interception is provisioned directly on the SIP
  nodes; siphon-sbc never stores warrants or targets and shows interception health only to a dedicated
  role.
- **No default passwords.** Every credential is generated or set at installation.

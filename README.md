<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/siphon-sbc-header-reversed.png">
    <img src="docs/assets/siphon-sbc-header.png" alt="SIPhon /sbc" width="100%">
  </picture>
</p>

A multi-tenant session border controller for carriers and hosted-SBC providers, built on
[siphon-sip](https://github.com/siphon-project/siphon-sip) (signalling) and
[siphon-rtp](https://github.com/siphon-project/siphon-rtp) (media).

siphon-sip and siphon-rtp do the work on the wire: B2BUA topology hiding, header policies, media
anchoring and transcoding, SRTP, STIR/SHAKEN, lawful intercept and SIPREC. siphon-sbc is the layer an
operator runs them with: tenants and customers, peers and carriers, routing, rating, admission control,
fraud controls, charging, call records and tracing, behind one API and console.

> **Status: pre-release.** The repository is being built in the open. Nothing here is ready for
> production traffic yet; see [CHANGELOG.md](CHANGELOG.md) for what exists today.

## How it fits together

siphon-sbc never sits in the call path. siphon-sip asks it for decisions and data through published
seams, and siphon-sbc answers from its own state:

- **Routing:** siphon-sip's least-cost-routing API. Each call's routes come from the customer's routing
  plan, carrier rates, time bands, carrier health and quality, admission limits and the margin guard.
- **Peers and carriers:** siphon-sip's gateway and registrant backends, polled and pushed.
- **Credentials:** a restricted database view siphon-sip reads for digest authentication.
- **Records:** call detail records and HEP traffic flow back into siphon-sbc.

Per-tenant, per-customer and per-carrier changes take effect through those seams without restarting a
SIP node. siphon-sbc is deployed on Kubernetes beside siphon-sip and siphon-rtp, with Postgres, Valkey
and ClickHouse.

See [docs/architecture.md](docs/architecture.md) for the design.

## Building

```sh
cargo build --workspace
cargo test --workspace
```

The storage tests need a Postgres server and run with the `postgres-tests` feature:

```sh
SIPHON_SBC_TEST_DATABASE_URL=postgresql://user:password@127.0.0.1:5432/postgres \
  cargo test --workspace --all-features
```

## Deploying

siphon-sbc runs on Kubernetes. The Helm chart in `deploy/helm/siphon-sbc` deploys the controller with a
CloudNativePG database (the operator is a prerequisite) or an external Postgres, and the `Dockerfile`
builds the image. See [docs/deploy.md](docs/deploy.md).

## Security

Please report vulnerabilities privately; see [SECURITY.md](SECURITY.md).

## License

MIT, see [LICENSE](LICENSE).

<!-- sponsors:start -->
<!-- sponsors:end -->

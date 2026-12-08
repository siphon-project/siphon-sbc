# Architecture

siphon-sbc is the management and decision layer of a session border controller whose signalling and
media are siphon-sip and siphon-rtp. This document describes the design; [CHANGELOG.md](../CHANGELOG.md)
says which parts exist today.

## Shape

```
 peers, carriers --SIP--> siphon-sip --RTP--> siphon-rtp
                            |  routing queries, gateway and registrant polls, credential view,
                            |  call records, HEP
                            v
                       siphon-sbc  <-- console and REST API
                            |
              Postgres, Valkey, ClickHouse
```

- **Out of the call path.** siphon-sbc never relays SIP or media and never holds a call. siphon-sip
  asks it for each routing decision and reads peers, carriers and credentials from it through
  published data seams; call records and HEP traffic flow back. A siphon-sbc restart drops no call.
- **No restart for business changes.** Anything that changes per tenant, customer, peer, carrier or
  rate reaches the SIP nodes through those seams at runtime. Only node-level settings (listeners,
  media profiles, charging peers) are rendered into node configuration and rolled out with a drain.
- **Stateless replicas.** siphon-sbc runs as interchangeable replicas. Durable state is in Postgres,
  shared live counters (admission control, fraud velocity) in Valkey, captured traffic in ClickHouse.
- **Kubernetes.** The product is deployed with a Helm chart; Postgres runs highly available with a
  primary and hot standbys, and every siphon-sbc connection is written to survive a failover.

## Tenancy

One installation serves several tenants, each an operator with its own carriers, rates, customers,
brand and hostnames. A single-operator installation is one tenant. Every query runs under a scope
(platform, tenant or customer), and every tenant row carries its tenant, with references that include
it, so isolation holds in the schema and not only in the API.

## The routing decision

A routing query from siphon-sip is answered in one pass over an in-memory snapshot of the tenant's
configuration:

1. resolve the tenant, customer, peer and routing plan;
2. apply fraud rules;
3. look up number portability where configured;
4. pick the time band from the tenant's calendars;
5. find the candidate carriers by longest prefix;
6. drop carriers that are unhealthy or below their quality thresholds;
7. apply admission limits per carrier and per customer;
8. apply overload policy;
9. drop carriers that would sell below cost (the margin guard);
10. order what remains and return it, with the rates stamped for the call record, or refuse the call
    with a SIP final response carrying a Q.850 cause.

The decision logic lives in `siphon-sbc-routing`, which has no I/O and no clock, so the live answer, the
simulator and the tests run the same code.

## Crates

| Crate | Owns | Depends on |
|---|---|---|
| `siphon-sbc-routing` | The routing decision: prefixes, rates, ordering. No I/O. | nothing of ours |
| `siphon-sbc-core` | Configuration, the Postgres pool, migrations, the instance registry, domain storage. | nothing of ours yet; routing once rate decks are stored |
| `siphon-sbc-api` | The HTTP API and the seams siphon-sip calls. | core |
| `siphon-sbc` | The binary: configuration loading, startup, migrations, shutdown. | api, core |

## Migrations and rolling upgrades

Migrations are numbered SQL files embedded in the binary. Each is either expanding (it only adds, and
older releases keep working) or contracting (it raises the oldest schema an older release can run
against). A release refuses to start against a schema it cannot run with, and does not apply a
migration while a live instance of an older release would break under it. They run one at a time,
each in its own transaction, under an advisory lock.

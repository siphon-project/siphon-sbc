# Deploying siphon-sbc

siphon-sbc is deployed on Kubernetes, with the Helm chart in `deploy/helm/siphon-sbc`.

## Prerequisites

- Kubernetes 1.29 or newer, with a CNI that enforces `NetworkPolicy`.
- The [CloudNativePG](https://cloudnative-pg.io/) operator, installed in the cluster, if the chart is to
  create the database (the default). The chart does not install it. With `postgres.cnpg.enabled=false`
  any Postgres you provide works instead.
- An image in a registry the cluster can pull from. The repository's `Dockerfile` builds it:
  `docker build -t registry.example.com/siphon-sbc:0.1.0 .`

## Install

```sh
helm install sbc deploy/helm/siphon-sbc \
  --namespace sbc --create-namespace \
  --set image.repository=registry.example.com/siphon-sbc \
  --set 'networkPolicy.ingress.from[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name=gateway'
```

With the defaults this creates a three-instance CloudNativePG `Cluster`, two controller pods, a Service,
a PodDisruptionBudget and a NetworkPolicy. `kubectl rollout status deployment/sbc-siphon-sbc` waits for
the pods; `/ready` stays failing until the database is reachable and its schema matches the release.

## Values

`values.yaml` documents every key. The ones you will set:

| Key | Default | |
| --- | --- | --- |
| `image.repository`, `image.tag`, `image.digest` | `siphon-sbc`, appVersion | No registry is baked in. A digest wins over the tag. |
| `replicaCount` | `2` | Each pod's node id is its pod name. |
| `postgres.cnpg.enabled` | `true` | Render a CloudNativePG `Cluster` and wire to it. |
| `postgres.cnpg.instances`, `.storage.size`, `.storage.storageClass` | `3`, `10Gi`, cluster default | |
| `postgres.external.url`, `.passwordSecret`, `.caSecret` | empty | An operator-provided database. The URL carries no password; the Secrets are mounted as files. |
| `networkPolicy.ingress.from` | `[]` | `NetworkPolicyPeer` entries allowed to reach the HTTP port. Empty allows nothing. |
| `networkPolicy.egress.postgres.to` | `[]` | Peers of an external database. Empty allows the port to any destination. |
| `resources`, `topologySpread`, `podDisruptionBudget` | see file | |

### Database wiring

With CloudNativePG the URL is `postgresql://<owner>@<cluster>-rw:5432/<database>?sslmode=require`, where
`<cluster>-rw` is the operator's read-write Service (it follows the primary through a failover). The
password is read from the key `password` of the `<cluster>-app` Secret and the CA from the key `ca.crt`
of the `<cluster>-ca` Secret, both mounted as files. The pool verifies the server certificate against
that CA like `verify-full`; the operator's server certificate covers the `<cluster>-rw` name.

The `Cluster` carries `helm.sh/resource-policy: keep`, so `helm uninstall` leaves the database and its
volumes. Delete it with `kubectl delete cluster` when that is what you mean.

## Upgrade and migrations

`helm upgrade` runs `siphon-sbc migrate` in a Job before the pods roll (a pre-upgrade hook, deleted when
it succeeds). A failed Job fails the upgrade and leaves the running pods alone. On first install with a
chart-managed database the Job is a post-install hook instead, since the database does not exist
earlier; it waits for the database and its Secrets. With an external database it also runs pre-install.

`serve` migrates on start too, under an advisory lock, and refuses to apply what a still-running older
release could not run against. So the Job is the clean path, not the only one: with `migration.enabled=false`
the first new pod migrates and the rest wait on the lock. The rolling update (`maxUnavailable: 0`)
keeps the old release serving until the new pods are ready.

## Security posture

- Pods meet the Pod Security `restricted` profile: non-root uid 10001, read-only root filesystem, all
  capabilities dropped, no privilege escalation, `RuntimeDefault` seccomp.
- The image is distroless (no shell, no package manager) and the Kubernetes API token is not mounted.
- No secret is in the ConfigMap, only the paths of mounted Secret files. The database connection is
  TLS with a verified certificate.
- The NetworkPolicy denies everything for these pods except ingress to the HTTP port from
  `networkPolicy.ingress.from`, DNS, and Postgres. Kubelet probes are node-local traffic, which CNIs
  allow. The CloudNativePG pods need their own policy if the namespace is default-deny.
- Logs are JSON lines on stdout. `SIGTERM` finishes requests in flight within
  `terminationGracePeriodSeconds`.

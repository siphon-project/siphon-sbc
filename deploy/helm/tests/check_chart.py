#!/usr/bin/env python3
"""Offline checks of the rendered chart, for when no schema validator is at hand.

Run as `python3 -I deploy/helm/tests/check_chart.py` from the repository root. It renders the chart
with `helm template` (default values, then the external-database values) and asserts the fields that
carry the security and availability posture, so a template edit that drops one fails here.
"""

import pathlib
import subprocess
import sys

import yaml

HERE = pathlib.Path(__file__).resolve().parent
CHART = HERE.parent / "siphon-sbc"
FAILURES = []


def check(condition, message):
    if not condition:
        FAILURES.append(message)
        print(f"FAIL: {message}")


def helm(*arguments):
    return subprocess.run(
        ["helm", "template", "rel", str(CHART), *arguments],
        capture_output=True,
        text=True,
        check=False,
    )


def render(*arguments):
    result = helm(*arguments)
    if result.returncode != 0:
        print(result.stderr)
        sys.exit("helm template failed")
    documents = [d for d in yaml.safe_load_all(result.stdout) if d]
    return {(d["kind"], d["metadata"]["name"]): d for d in documents}, documents


def of_kind(documents, kind):
    return [d for d in documents if d["kind"] == kind]


def the_only(documents, kind):
    found = of_kind(documents, kind)
    check(len(found) == 1, f"expected one {kind}, found {len(found)}")
    return found[0] if found else {"spec": {}, "metadata": {}}


def volume(pod, name):
    return next((v for v in pod.get("volumes", []) if v["name"] == name), None)


def check_pod(label, pod, container):
    check(pod["securityContext"]["runAsNonRoot"] is True, f"{label}: pod runAsNonRoot")
    check(pod["securityContext"]["seccompProfile"]["type"] == "RuntimeDefault", f"{label}: pod seccomp")
    check(pod["automountServiceAccountToken"] is False, f"{label}: no service account token")
    context = container["securityContext"]
    check(context["readOnlyRootFilesystem"] is True, f"{label}: read-only root")
    check(context["allowPrivilegeEscalation"] is False, f"{label}: no privilege escalation")
    check(context["capabilities"]["drop"] == ["ALL"], f"{label}: drop ALL")
    check(context["runAsNonRoot"] is True and context["runAsUser"] == 10001, f"{label}: uid 10001")
    env = {e["name"]: e for e in container["env"]}
    node = env.get("SIPHON_SBC_NODE_ID", {})
    check(
        node.get("valueFrom", {}).get("fieldRef", {}).get("fieldPath") == "metadata.name",
        f"{label}: SIPHON_SBC_NODE_ID from the pod name",
    )


def check_deployment(documents, secrets):
    deployment = the_only(documents, "Deployment")
    spec = deployment["spec"]
    check(spec["replicas"] == 2, "two replicas by default")
    pod = spec["template"]["spec"]
    container = pod["containers"][0]
    check_pod("deployment", pod, container)
    check(container["args"][:2] == ["serve", "--config"], "serve with a config")
    for probe, path in (("livenessProbe", "/health"), ("readinessProbe", "/ready"), ("startupProbe", "/health")):
        check(container.get(probe, {}).get("httpGet", {}).get("path") == path, f"{probe} on {path}")
    check("memory" in container["resources"]["limits"], "a memory limit")
    check(pod["terminationGracePeriodSeconds"] > 0, "terminationGracePeriodSeconds set")
    keys = {t["topologyKey"] for t in pod["topologySpreadConstraints"]}
    check(keys == {"kubernetes.io/hostname", "topology.kubernetes.io/zone"}, "topology spread by node and zone")
    for name, secret_name, key in secrets:
        mounted = volume(pod, name)
        check(
            mounted is not None
            and mounted["secret"]["secretName"] == secret_name
            and mounted["secret"]["items"][0]["key"] == key,
            f"{name} mounts {secret_name}/{key}",
        )
    # The Service and the budget select the controller pods only, not the migration pod.
    selector = deployment["spec"]["selector"]["matchLabels"]
    check(the_only(documents, "Service")["spec"]["selector"] == selector, "Service selects the Deployment's pods")
    check(the_only(documents, "PodDisruptionBudget")["spec"]["selector"]["matchLabels"] == selector, "PDB selects them too")
    return pod


def check_migration(documents, events):
    job = the_only(documents, "Job")
    annotations = job["metadata"]["annotations"]
    check(annotations["helm.sh/hook"] == events, f"migration hook runs at {events}")
    check("hook-succeeded" in annotations["helm.sh/hook-delete-policy"], "migration hook is deleted when done")
    check("before-hook-creation" in annotations["helm.sh/hook-delete-policy"], "and before the next")
    pod = job["spec"]["template"]["spec"]
    container = pod["containers"][0]
    check(container["args"][0] == "migrate", "the Job runs migrate")
    check_pod("migration job", pod, container)
    check(job["spec"]["template"]["spec"]["restartPolicy"] == "Never", "Job pods do not restart in place")
    hooked = [d for d in of_kind(documents, "ConfigMap") if "helm.sh/hook" in d["metadata"].get("annotations", {})]
    check(len(hooked) == 1 and hooked[0]["metadata"]["annotations"]["helm.sh/hook"] == events, "the Job has its own hooked ConfigMap")


def check_config(documents, expect):
    configmap = next(d for d in of_kind(documents, "ConfigMap") if "helm.sh/hook" not in d["metadata"].get("annotations", {}))
    config = yaml.safe_load(configmap["data"]["config.yaml"])
    check("node" not in config, "the ConfigMap has no node: the pod name supplies it")
    check(config["http"]["listen"] == "0.0.0.0:8080", "listens on all interfaces in the pod")
    for key, value in expect.items():
        check(config["database"].get(key) == value, f"database.{key} is {value!r}, got {config['database'].get(key)!r}")


def check_policy(documents, ingress_from, postgres_to):
    policy = the_only(documents, "NetworkPolicy")["spec"]
    check(set(policy["policyTypes"]) == {"Ingress", "Egress"}, "default deny both ways")
    check(policy.get("ingress", [{}])[0].get("from") == ingress_from if ingress_from else "ingress" not in policy, "ingress only from the configured peers")
    ports = [p["port"] for rule in policy["egress"] for p in rule["ports"]]
    check(53 in ports and 5432 in ports, "egress to DNS and Postgres")
    postgres = next(rule for rule in policy["egress"] if rule["ports"][0]["port"] == 5432)
    check(postgres.get("to") == postgres_to, "egress to Postgres goes where configured")


def main():
    _, documents = render()
    check_deployment(documents, [("db-password", "rel-siphon-sbc-db-app", "password"), ("db-ca", "rel-siphon-sbc-db-ca", "ca.crt")])
    check_migration(documents, "post-install,pre-upgrade")
    check_config(
        documents,
        {
            "url": "postgresql://app@rel-siphon-sbc-db-rw:5432/app?sslmode=require",
            "password_file": "/etc/siphon-sbc/db-password/password",
            "ca_file": "/etc/siphon-sbc/db-ca/ca.crt",
        },
    )
    cluster = the_only(documents, "Cluster")
    check(cluster["apiVersion"] == "postgresql.cnpg.io/v1", "CNPG Cluster apiVersion")
    check(cluster["spec"]["instances"] == 3, "three database instances")
    check(cluster["metadata"]["name"] == "rel-siphon-sbc-db", "Cluster name matches the -rw host in the URL")
    check_policy(documents, None, [{"podSelector": {"matchLabels": {"cnpg.io/cluster": "rel-siphon-sbc-db"}}}])

    _, documents = render("-f", str(HERE / "external-postgres.values.yaml"))
    check_deployment(documents, [("db-password", "sbc-db-credentials", "pw"), ("db-ca", "sbc-db-ca", "root.pem")])
    check_migration(documents, "pre-install,pre-upgrade")
    check(not of_kind(documents, "Cluster"), "no CNPG Cluster for an external database")
    check_config(
        documents,
        {
            "url": "postgresql://siphon_sbc@db.example.com:5432/siphon_sbc?sslmode=require",
            "password_file": "/etc/siphon-sbc/db-password/password",
            "ca_file": "/etc/siphon-sbc/db-ca/ca.crt",
        },
    )
    check_policy(
        documents,
        [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": "gateway"}}}],
        [{"ipBlock": {"cidr": "192.0.2.0/24"}}],
    )

    # Refusals: an external database with no URL, and a CA with a URL that would never use it.
    check(helm("--set", "postgres.cnpg.enabled=false").returncode != 0, "external without a URL is refused")
    check(
        helm(
            "--set", "postgres.cnpg.enabled=false",
            "--set", "postgres.external.url=postgresql://u@db.example.com/d",
            "--set", "postgres.external.caSecret.name=ca",
        ).returncode != 0,
        "a CA without sslmode=require is refused",
    )

    if FAILURES:
        sys.exit(f"{len(FAILURES)} check(s) failed")
    print("chart checks passed")


main()

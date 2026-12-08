{{- define "siphon-sbc.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "siphon-sbc.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "siphon-sbc.selectorLabels" -}}
app.kubernetes.io/name: {{ include "siphon-sbc.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "siphon-sbc.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "siphon-sbc.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "siphon-sbc.image" -}}
{{- if .Values.image.digest -}}
{{- printf "%s@%s" .Values.image.repository .Values.image.digest -}}
{{- else -}}
{{- printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) -}}
{{- end -}}
{{- end -}}

{{/* The CloudNativePG Cluster's name. */}}
{{- define "siphon-sbc.cnpgName" -}}
{{- default (printf "%s-db" (include "siphon-sbc.fullname" .)) .Values.postgres.cnpg.name -}}
{{- end -}}

{{/* The database URL, from CloudNativePG's read-write Service or the external one. */}}
{{- define "siphon-sbc.databaseUrl" -}}
{{- if .Values.postgres.cnpg.enabled -}}
{{- printf "postgresql://%s@%s-rw:5432/%s?sslmode=require" .Values.postgres.cnpg.owner (include "siphon-sbc.cnpgName" .) .Values.postgres.cnpg.database -}}
{{- else -}}
{{- $url := required "postgres.external.url is required when postgres.cnpg.enabled is false" .Values.postgres.external.url -}}
{{- if and .Values.postgres.external.caSecret.name (not (contains "sslmode=require" $url)) -}}
{{- fail "postgres.external.caSecret is set, so postgres.external.url must ask for sslmode=require" -}}
{{- end -}}
{{- $url -}}
{{- end -}}
{{- end -}}

{{/* The Secret and key of the database password, empty name when there is none. */}}
{{- define "siphon-sbc.passwordSecret" -}}
{{- if .Values.postgres.cnpg.enabled -}}
{{- printf "%s-app" (include "siphon-sbc.cnpgName" .) -}}
{{- else -}}
{{- .Values.postgres.external.passwordSecret.name -}}
{{- end -}}
{{- end -}}

{{- define "siphon-sbc.passwordKey" -}}
{{- if .Values.postgres.cnpg.enabled -}}password{{- else -}}{{ .Values.postgres.external.passwordSecret.key }}{{- end -}}
{{- end -}}

{{- define "siphon-sbc.caSecret" -}}
{{- if .Values.postgres.cnpg.enabled -}}
{{- printf "%s-ca" (include "siphon-sbc.cnpgName" .) -}}
{{- else -}}
{{- .Values.postgres.external.caSecret.name -}}
{{- end -}}
{{- end -}}

{{- define "siphon-sbc.caKey" -}}
{{- if .Values.postgres.cnpg.enabled -}}ca.crt{{- else -}}{{ .Values.postgres.external.caSecret.key }}{{- end -}}
{{- end -}}

{{/* config.yaml. The node is left out: SIPHON_SBC_NODE_ID, from the pod name, supplies it. */}}
{{- define "siphon-sbc.configYaml" -}}
http:
  listen: {{ printf "0.0.0.0:%d" (int .Values.http.port) | quote }}
database:
  url: {{ include "siphon-sbc.databaseUrl" . | quote }}
  pool_size: {{ int .Values.config.poolSize }}
{{- if include "siphon-sbc.passwordSecret" . }}
  password_file: /etc/siphon-sbc/db-password/password
{{- end }}
{{- if include "siphon-sbc.caSecret" . }}
  ca_file: /etc/siphon-sbc/db-ca/ca.crt
{{- end }}
{{- end -}}

{{/* The volumes and mounts both the Deployment and the migration Job need. */}}
{{- define "siphon-sbc.secretVolumes" -}}
{{- if include "siphon-sbc.passwordSecret" . }}
- name: db-password
  secret:
    secretName: {{ include "siphon-sbc.passwordSecret" . }}
    defaultMode: 0440
    items:
      - key: {{ include "siphon-sbc.passwordKey" . }}
        path: password
{{- end }}
{{- if include "siphon-sbc.caSecret" . }}
- name: db-ca
  secret:
    secretName: {{ include "siphon-sbc.caSecret" . }}
    defaultMode: 0440
    items:
      - key: {{ include "siphon-sbc.caKey" . }}
        path: ca.crt
{{- end }}
{{- end -}}

{{- define "siphon-sbc.secretMounts" -}}
{{- if include "siphon-sbc.passwordSecret" . }}
- name: db-password
  mountPath: /etc/siphon-sbc/db-password
  readOnly: true
{{- end }}
{{- if include "siphon-sbc.caSecret" . }}
- name: db-ca
  mountPath: /etc/siphon-sbc/db-ca
  readOnly: true
{{- end }}
{{- end -}}

{{- define "siphon-sbc.containerSecurityContext" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
runAsNonRoot: true
runAsUser: 10001
runAsGroup: 10001
capabilities:
  drop: ["ALL"]
seccompProfile:
  type: RuntimeDefault
{{- end -}}

{{- define "siphon-sbc.podSecurityContext" -}}
runAsNonRoot: true
runAsUser: 10001
runAsGroup: 10001
fsGroup: 10001
seccompProfile:
  type: RuntimeDefault
{{- end -}}

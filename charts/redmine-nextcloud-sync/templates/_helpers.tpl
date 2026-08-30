{{- define "rncs.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "rncs.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{- define "rncs.labels" -}}
helm.sh/chart: {{ include "rncs.chart" . }}
{{ include "rncs.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/component: synchronizer
app.kubernetes.io/part-of: redmine-nextcloud-sync
{{- end }}

{{- define "rncs.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "rncs.selectorLabels" -}}
app.kubernetes.io/name: {{ include "rncs.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "rncs.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "rncs.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{- define "rncs.image" -}}
{{- if .Values.image.digest -}}
{{ printf "%s@%s" .Values.image.repository .Values.image.digest }}
{{- else -}}
{{ printf "%s:%s" .Values.image.repository (default .Chart.AppVersion .Values.image.tag) }}
{{- end -}}
{{- end }}

{{- define "rncs.stateClaimName" -}}
{{- if .Values.persistence.existingClaim -}}
{{ .Values.persistence.existingClaim }}
{{- else -}}
{{ include "rncs.fullname" . }}-state
{{- end -}}
{{- end }}

{{- define "rncs.tomlString" -}}
{{ toJson . }}
{{- end }}

{{/*
Domain invariants JSON Schema cannot express. Fail fast at template time.
*/}}
{{- define "rncs.validateValues" -}}
{{- if not .Values.secrets.existingSecret -}}
{{- fail "secrets.existingSecret is required: create the credentials Secret first (the chart never creates one)" -}}
{{- end -}}
{{- $seen := list -}}
{{- range .Values.teamMembers -}}
{{- if has .redmineUserId $seen -}}
{{- fail (printf "duplicate teamMembers.redmineUserId: %v" .redmineUserId) -}}
{{- end -}}
{{- $seen = append $seen .redmineUserId -}}
{{- end -}}
{{- $inProgress := .Values.redmine.inProgressStatusIds -}}
{{- range default list .Values.redmine.additionalCalendarStatusIds -}}
{{- if has . $inProgress -}}
{{- fail (printf "redmine.additionalCalendarStatusIds overlaps redmine.inProgressStatusIds: %v" .) -}}
{{- end -}}
{{- end -}}
{{- if and .Values.tls.ca.configMapName .Values.tls.ca.secretName -}}
{{- fail "tls.ca.configMapName and tls.ca.secretName are mutually exclusive" -}}
{{- end -}}
{{- if and .Values.metrics.serviceMonitor.enabled (not .Values.service.enabled) -}}
{{- fail "metrics.serviceMonitor.enabled requires service.enabled=true" -}}
{{- end -}}
{{- if and .Values.networkPolicy.enabled (empty .Values.networkPolicy.ingress) (empty .Values.networkPolicy.egress) -}}
{{- fail "networkPolicy.enabled requires at least one ingress or egress rule; empty rules would deny all traffic" -}}
{{- end -}}
{{- if lt (int .Values.terminationGracePeriodSeconds) (add (int .Values.config.shutdownTimeoutSeconds) 10) -}}
{{- fail "terminationGracePeriodSeconds must be at least config.shutdownTimeoutSeconds + 10" -}}
{{- end -}}
{{- if and .Values.image.digest (not (regexMatch `^sha256:[0-9a-f]{64}$` .Values.image.digest)) -}}
{{- fail (printf "image.digest must match sha256:<64 hex>, got %q" .Values.image.digest) -}}
{{- end -}}
{{- if .Values.config.developmentAllowHttp -}}
{{- printf "WARNING: developmentAllowHttp=true allows plain HTTP to Redmine/Nextcloud; do not use in production\n" -}}
{{- end -}}
{{- end }}

{{- define "mvmeter.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "mvmeter.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else if contains (include "mvmeter.name" .) .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name (include "mvmeter.name" .) | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}

{{- define "mvmeter.selectorLabels" -}}
app.kubernetes.io/name: {{ include "mvmeter.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "mvmeter.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{ include "mvmeter.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "mvmeter.image" -}}
{{ .Values.image.repository }}:{{ .Values.image.tag | default .Chart.AppVersion }}
{{- end }}

{{/* Host cgroup roots are mounted under this prefix, not over the
container's own /sys/fs/cgroup. */}}
{{- define "mvmeter.cgroupMount" -}}
/host{{ . }}
{{- end }}

{{- define "mvmeter.ledger" -}}
{{ .Values.agent.dataDir }}/{{ .Values.agent.ledgerFile }}
{{- end }}

{{- define "mvmeter.priceModelConfigMap" -}}
{{- if .Values.exporter.existingPriceModelConfigMap }}
{{- .Values.exporter.existingPriceModelConfigMap }}
{{- else if .Values.exporter.priceModel }}
{{- include "mvmeter.fullname" . }}-prices
{{- end }}
{{- end }}

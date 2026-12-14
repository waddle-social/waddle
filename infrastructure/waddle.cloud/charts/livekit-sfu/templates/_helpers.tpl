{{/*
Expand the name of the chart.
*/}}
{{- define "livekit-sfu.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Use the release name for owned resources. Helm limits release names to 53
characters, leaving room for the Service and Secret suffixes.
*/}}
{{- define "livekit-sfu.fullname" -}}
{{- .Release.Name -}}
{{- end -}}

{{/*
Common labels.
*/}}
{{- define "livekit-sfu.labels" -}}
helm.sh/chart: {{ include "livekit-sfu.chart" . }}
{{ include "livekit-sfu.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/*
Selector labels.
*/}}
{{- define "livekit-sfu.selectorLabels" -}}
app.kubernetes.io/name: {{ include "livekit-sfu.name" . | quote }}
app.kubernetes.io/instance: {{ .Release.Name | quote }}
{{- end -}}

{{/*
Chart label.
*/}}
{{- define "livekit-sfu.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Service account name.
*/}}
{{- define "livekit-sfu.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- include "livekit-sfu.fullname" . -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/*
API keys secret name.
*/}}
{{- define "livekit-sfu.apiKeysSecretName" -}}
{{- if .Values.apiKeys.existingSecret -}}
{{- .Values.apiKeys.existingSecret -}}
{{- else -}}
{{- printf "%s-api-keys" (include "livekit-sfu.fullname" .) -}}
{{- end -}}
{{- end -}}

{{/* RTC media ports are shared by ingress and egress. */}}
{{- define "livekit-sfu.rtcPorts" -}}
{{- with .Values.livekit.rtc }}
{{- if .tcp_port }}
- port: {{ .tcp_port | quote }}
  protocol: TCP
{{- end }}
{{- if .udp_port }}
- port: {{ .udp_port | quote }}
  protocol: UDP
{{- else }}
- port: {{ .port_range_start | quote }}
  endPort: {{ .port_range_end }}
  protocol: UDP
{{- end }}
{{- end }}
{{- end -}}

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

{{/*
The store's data pods and their Service. The sentinels add
"-sentinel".
*/}}
{{- define "livekit-sfu.store.fullname" -}}
{{- printf "%s-store" (include "livekit-sfu.fullname" .) -}}
{{- end -}}

{{/*
The files of the store's pods, and the ConfigMap that holds them. Its name
follows its content: running pods see a change of a ConfigMap they mount, and
their probes would then call a script they do not match. With a new name, only
the pods that an update or a rollback replaces get the new files.
*/}}
{{- define "livekit-sfu.store.files" -}}
{{- range list "store.sh" "valkey.conf" }}
{{ . }}: |
  {{- $.Files.Get (printf "files/store/%s" .) | nindent 2 }}
{{- end }}
{{- end -}}

{{- define "livekit-sfu.store.filesName" -}}
{{- printf "%s-%s" (include "livekit-sfu.store.fullname" .) (include "livekit-sfu.store.files" . | sha256sum | trunc 10) -}}
{{- end -}}

{{/*
Selector labels of the store's pods. The name differs from the SFU's, whose
Services select by name and instance. Pass (dict "root" $ "component" ...).
*/}}
{{- define "livekit-sfu.store.selectorLabels" -}}
app.kubernetes.io/name: {{ printf "%s-store" (include "livekit-sfu.name" .root | trunc 57 | trimSuffix "-") | quote }}
app.kubernetes.io/instance: {{ .root.Release.Name | quote }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "livekit-sfu.store.labels" -}}
helm.sh/chart: {{ include "livekit-sfu.chart" .root }}
{{ include "livekit-sfu.store.selectorLabels" . }}
app.kubernetes.io/version: {{ splitList "@" .root.Values.store.image.tag | first | quote }}
app.kubernetes.io/managed-by: {{ .root.Release.Service }}
{{- end -}}

{{/*
How the release's SFU and recorder reach the store: the `redis` block of their
configuration, without the two passwords. They come from the Secret in
store.auth. The SFU reads them from LIVEKIT_REDIS_PASSWORD and
LIVEKIT_REDIS_SENTINEL_PASSWORD.
*/}}
{{- define "livekit-sfu.store.redis" -}}
sentinel_master_name: {{ .Release.Name | quote }}
sentinel_addresses:
{{- $sentinels := printf "%s-sentinel" (include "livekit-sfu.store.fullname" .) }}
{{- range until 3 }}
  - {{ printf "%s-%d.%s.%s.svc:26379" $sentinels . $sentinels $.Release.Namespace | quote }}
{{- end }}
{{- end -}}

{{/*
What readiness and liveness ask. With a store, `/` answers only while the SFU
gets its own pings back through the store. Without the store the calls go on, so
it must not cost the pod its media ports or end them.
*/}}
{{- define "livekit-sfu.aliveEndpoint" -}}
{{- if .Values.store.enabled -}}
path: /metrics
port: prometheus
{{- else -}}
path: /
port: http
{{- end -}}
{{- end -}}

{{- define "livekit-sfu.turnName" -}}
{{- printf "%s-turn" (include "livekit-sfu.fullname" .) -}}
{{- end -}}

{{- define "livekit-sfu.coturn.selectorLabels" -}}
app.kubernetes.io/name: coturn
app.kubernetes.io/instance: {{ .Release.Name | quote }}
app.kubernetes.io/component: coturn
{{- end -}}

{{- define "livekit-sfu.coturn.labels" -}}
helm.sh/chart: {{ include "livekit-sfu.chart" . }}
{{ include "livekit-sfu.coturn.selectorLabels" . }}
app.kubernetes.io/version: {{ splitList "@" .Values.coturn.image.tag | first | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/*
Read coturn.enabled through this helper: a release upgraded with
--reuse-values from a chart before 0.7.0 has no coturn values at all.
*/}}
{{- define "livekit-sfu.coturnEnabled" -}}
{{- if (.Values.coturn | default dict).enabled -}}true{{- end -}}
{{- end -}}

{{- define "livekit-sfu.embeddedTurnEnabled" -}}
{{- if and (not (include "livekit-sfu.coturnEnabled" .)) .Values.livekit.turn.enabled -}}true{{- end -}}
{{- end -}}

{{- define "livekit-sfu.turnSelectorLabels" -}}
{{- if include "livekit-sfu.coturnEnabled" . -}}
{{- include "livekit-sfu.coturn.selectorLabels" . -}}
{{- else -}}
{{- include "livekit-sfu.selectorLabels" . -}}
{{- end -}}
{{- end -}}

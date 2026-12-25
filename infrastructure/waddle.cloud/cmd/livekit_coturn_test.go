package cmd

import (
	"io"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"testing"

	yamlv3 "gopkg.in/yaml.v3"
	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/yaml"
)

func TestCoturnOffPreservesLivekitManifest(t *testing.T) {
	values := readYAML[struct {
		Coturn struct {
			Enabled *bool
		}
	}](t, "../charts/livekit-sfu/values.yaml")
	if values.Coturn.Enabled == nil || *values.Coturn.Enabled {
		t.Fatal("coturn.enabled must explicitly default to false")
	}
	for _, test := range []struct {
		name      string
		overrides []string
	}{
		{name: "default"},
		{"explicitly disabled", []string{"coturn.enabled=false"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			args := append([]string{"livekit.turn.ttl_seconds=7200"}, test.overrides...)
			out, err := renderLivekitChart(t, args...)
			if err != nil {
				t.Fatalf("render: %v\n%s", err, out)
			}
			decoder := yamlv3.NewDecoder(strings.NewReader(out))
			for {
				var resource struct {
					Kind     string
					Metadata struct {
						Name   string
						Labels map[string]string
					}
				}
				if err := decoder.Decode(&resource); err == io.EOF {
					break
				} else if err != nil {
					t.Fatalf("decode manifest: %v", err)
				}
				labels := resource.Metadata.Labels
				if labels["app.kubernetes.io/component"] == "coturn" || labels["app.kubernetes.io/name"] == "coturn" {
					t.Errorf("coturn label on %s %s", resource.Kind, resource.Metadata.Name)
				}
			}

			config := renderLivekitConfigYAML(t, args...)
			embedded := turnConfig(t, config)
			for key, want := range map[string]any{
				"enabled": true, "domain": "turn.waddle.social",
				"tls_port": 443, "udp_port": 30478, "external_tls": false,
				"ttl_seconds": 7200, "allow_restricted_peer_cidrs": []any{},
				"relay_range_start": 30000, "relay_range_end": 40000,
			} {
				if got := embedded[key]; !reflect.DeepEqual(got, want) {
					t.Errorf("turn.%s = %v, want %v", key, got, want)
				}
			}
			if _, exists := config["rtc"].(map[string]any)["turn_servers"]; exists {
				t.Error("rtc.turn_servers is present with coturn disabled")
			}

			var sfu appsv1.Deployment
			readLivekitTemplate(t, "templates/deployment.yaml", &sfu, args...)
			for _, template := range []string{"templates/turn-service.yaml", "templates/turn-udp-nodeport-service.yaml"} {
				var service corev1.Service
				readLivekitTemplate(t, template, &service, args...)
				if len(service.Spec.Selector) == 0 || !policySelects(service.Spec.Selector, sfu.Spec.Template.Labels) {
					t.Errorf("TURN Service %s must select the SFU pod, got %v", service.Name, service.Spec.Selector)
				}
			}
		})
	}
}

// `helm upgrade --reuse-values` renders a new chart with the previous
// version's defaults. A release from before coturn then has no coturn values.
func livekitChartWithoutCoturnDefaults(t *testing.T) string {
	t.Helper()
	chart := t.TempDir()
	if err := os.CopyFS(chart, os.DirFS(livekitChartPath)); err != nil {
		t.Fatalf("copy chart: %v", err)
	}
	values := readYAML[map[string]any](t, filepath.Join(livekitChartPath, "values.yaml"))
	if _, exists := values["coturn"]; !exists {
		t.Fatal("values.yaml has no coturn defaults to remove")
	}
	delete(values, "coturn")
	raw, err := yaml.Marshal(values)
	if err != nil {
		t.Fatalf("marshal values: %v", err)
	}
	if err := os.WriteFile(filepath.Join(chart, "values.yaml"), raw, 0o600); err != nil {
		t.Fatalf("write values: %v", err)
	}
	return chart
}

func TestLivekitUpgradeWithReusedValuesKeepsTheManifest(t *testing.T) {
	want, err := renderLivekitChart(t)
	if err != nil {
		t.Fatalf("render: %v\n%s", err, want)
	}
	got, err := renderLivekitReleaseOf(t, livekitChartWithoutCoturnDefaults(t), "livekit-sfu", livekitBaselineArgs...)
	if err != nil {
		t.Fatalf("render without coturn defaults: %v\n%s", err, got)
	}
	if got != want {
		t.Fatal("the manifest changes when the coturn defaults are missing")
	}
}

func TestCoturnWithReusedValuesNamesTheRightUpgradeFlag(t *testing.T) {
	args := append([]string{}, livekitBaselineArgs...)
	for _, value := range coturnTestValues {
		args = append(args, "--set", value)
	}
	out, err := renderLivekitReleaseOf(t, livekitChartWithoutCoturnDefaults(t), "livekit-sfu", args...)
	if err == nil || !strings.Contains(out, "--reset-then-reuse-values") {
		t.Fatalf("wanted a render error naming --reset-then-reuse-values, got %v\n%s", err, out)
	}
}

var coturnTestValues = []string{
	"coturn.enabled=true",
	"coturn.host=turn.tenant.example",
	"coturn.udpPort=31078",
	"coturn.tlsPort=5349",
	"coturn.nodePort=31078",
	"coturn.ttlSeconds=1234",
	"coturn.peerIP=192.0.2.10",
	"coturn.auth.existingSecret=tenant-turn-auth",
}

func TestCoturnReplacesEmbeddedTURN(t *testing.T) {
	config := renderLivekitConfigYAML(t, coturnTestValues...)
	if turn := turnConfig(t, config); turn["enabled"] != false {
		t.Fatalf("embedded TURN enabled = %v, want false", turn["enabled"])
	}
	rtc := config["rtc"].(map[string]any)
	want := []any{
		map[string]any{"host": "turn.tenant.example", "port": 31078, "protocol": "udp", "secret_file": "/etc/livekit/coturn/shared-secret", "ttl": 1234},
		map[string]any{"host": "turn.tenant.example", "port": 5349, "protocol": "tls", "secret_file": "/etc/livekit/coturn/shared-secret", "ttl": 1234},
	}
	if !reflect.DeepEqual(rtc["turn_servers"], want) {
		t.Fatalf("rtc.turn_servers = %v, want %v", rtc["turn_servers"], want)
	}
}

func TestCoturnRequiresReleaseValues(t *testing.T) {
	for _, field := range []string{
		"coturn.host", "coturn.udpPort", "coturn.tlsPort", "coturn.nodePort",
		"coturn.ttlSeconds", "coturn.peerIP", "coturn.auth.existingSecret", "turn.secretName",
	} {
		t.Run(field, func(t *testing.T) {
			args := append(append([]string{}, coturnTestValues...), field+"=null")
			out, err := renderLivekitChart(t, args...)
			if err == nil || !strings.Contains(out, field) {
				t.Fatalf("wanted render error naming %s, got %v", field, err)
			}
		})
	}
}

func TestCoturnServicesAndSecretWiring(t *testing.T) {
	var sfu, turn appsv1.Deployment
	for template, deployment := range map[string]*appsv1.Deployment{
		"templates/deployment.yaml": &sfu, "templates/coturn-deployment.yaml": &turn,
	} {
		readLivekitTemplate(t, template, deployment, coturnTestValues...)
	}
	validateMount := func(pod corev1.PodSpec, mountPath string) {
		t.Helper()
		for _, mount := range pod.Containers[0].VolumeMounts {
			if mount.MountPath != mountPath || !mount.ReadOnly {
				continue
			}
			for _, volume := range pod.Volumes {
				if volume.Name == mount.Name && volume.Secret != nil &&
					volume.Secret.SecretName == "tenant-turn-auth" &&
					len(volume.Secret.Items) == 1 && volume.Secret.Items[0] == (corev1.KeyToPath{Key: "shared-secret", Path: "shared-secret"}) &&
					volume.Secret.DefaultMode != nil && *volume.Secret.DefaultMode == 0440 {
					return
				}
			}
		}
		t.Fatalf("missing shared Secret volume at %s", mountPath)
	}
	validateMount(sfu.Spec.Template.Spec, "/etc/livekit/coturn")
	validateMount(turn.Spec.Template.Spec, "/etc/coturn/shared")

	for _, port := range sfu.Spec.Template.Spec.Containers[0].Ports {
		if strings.HasPrefix(port.Name, "turn-") {
			t.Errorf("SFU still exposes port %s", port.Name)
		}
	}
	for _, test := range []struct {
		template, suffix, portName string
		port, nodePort             int32
	}{
		{"templates/turn-service.yaml", "-turn", "turn-tls", 5349, 0},
		{"templates/turn-udp-nodeport-service.yaml", "-turn-udp", "turn-udp", 31078, 31078},
	} {
		var service corev1.Service
		readLivekitTemplate(t, test.template, &service, coturnTestValues...)
		port := service.Spec.Ports[0]
		if service.Name != "livekit-sfu"+test.suffix || port.Port != test.port || port.NodePort != test.nodePort || port.TargetPort.String() != test.portName {
			t.Errorf("wrong TURN service %s: %+v", service.Name, port)
		}
		if len(service.Spec.Selector) == 0 || !policySelects(service.Spec.Selector, turn.Spec.Template.Labels) || policySelects(service.Spec.Selector, sfu.Spec.Template.Labels) {
			t.Errorf("TURN Service %s selects %v", service.Name, service.Spec.Selector)
		}
	}

	container := turn.Spec.Template.Spec.Containers[0]
	sc := container.SecurityContext
	if sc == nil || sc.RunAsNonRoot == nil || !*sc.RunAsNonRoot ||
		sc.ReadOnlyRootFilesystem == nil || !*sc.ReadOnlyRootFilesystem ||
		sc.AllowPrivilegeEscalation == nil || *sc.AllowPrivilegeEscalation ||
		sc.Capabilities == nil || !reflect.DeepEqual(sc.Capabilities.Add, []corev1.Capability{"NET_BIND_SERVICE"}) ||
		!reflect.DeepEqual(sc.Capabilities.Drop, []corev1.Capability{"ALL"}) {
		t.Errorf("wrong coturn security context: %+v", sc)
	}
	if !livekitImageDigestRE.MatchString(container.Image) {
		t.Errorf("unpinned coturn image: %s", container.Image)
	}
	if container.Lifecycle == nil || container.Lifecycle.PreStop == nil || container.Lifecycle.PreStop.Exec == nil ||
		!reflect.DeepEqual(container.Lifecycle.PreStop.Exec.Command, []string{"/bin/sh", "/etc/coturn/base/drain.sh"}) {
		t.Error("coturn preStop does not run drain.sh")
	}
}

func readLivekitTemplate(t *testing.T, template string, target any, overrides ...string) {
	t.Helper()
	out, err := renderLivekitTemplate(t, template, overrides...)
	if err != nil {
		t.Fatalf("render %s: %v\n%s", template, err, out)
	}
	if err := yaml.Unmarshal([]byte(out), target); err != nil {
		t.Fatalf("decode %s: %v", template, err)
	}
}

func TestCoturnEgressSelectsOnlyReleaseMedia(t *testing.T) {
	ports := []any{map[string]any{"ports": []any{map[string]any{"port": "30882", "protocol": "UDP"}}}}
	endpointRule := map[string]any{
		"toEndpoints": []any{map[string]any{"matchLabels": map[string]any{
			"app.kubernetes.io/name":          "livekit-sfu",
			"app.kubernetes.io/instance":      "livekit-sfu",
			"k8s:io.kubernetes.pod.namespace": livekitTestNamespace,
		}}},
		"toPorts": ports,
	}
	nodeRule := map[string]any{
		"toEntities": []any{"host", "remote-node"},
		"toPorts":    ports,
	}
	for _, test := range []struct {
		name     string
		override string
		want     []map[string]any
	}{
		{"RTC NodePort enabled", "nodePorts.rtc.enabled=true", []map[string]any{endpointRule, nodeRule}},
		{"RTC NodePort disabled", "nodePorts.rtc.enabled=false", []map[string]any{endpointRule}},
	} {
		t.Run(test.name, func(t *testing.T) {
			args := append(append([]string{}, coturnTestValues...), test.override)
			var policy struct {
				Spec struct {
					Egress []map[string]any
				}
			}
			readLivekitTemplate(t, "templates/coturn-networkpolicy.yaml", &policy, args...)
			if got := policy.Spec.Egress; !reflect.DeepEqual(got, test.want) {
				t.Fatalf("coturn egress = %v, want %v", got, test.want)
			}
		})
	}
}

func TestLivekitCoturnProbesAreDistinct(t *testing.T) {
	var deployment appsv1.Deployment
	args := append(append([]string{}, coturnTestValues...),
		"coturn.probes.startup.periodSeconds=6",
		"coturn.probes.readiness.periodSeconds=11",
		"coturn.probes.liveness.periodSeconds=12")
	readLivekitTemplate(t, "templates/coturn-deployment.yaml", &deployment, args...)
	container := deployment.Spec.Template.Spec.Containers[0]
	for _, check := range []struct {
		name   string
		probe  *corev1.Probe
		period int32
		ports  []string
	}{
		{"startup", container.StartupProbe, 6, []string{"31078", "5349"}},
		{"readiness", container.ReadinessProbe, 11, []string{"5349"}},
		{"liveness", container.LivenessProbe, 12, []string{"31078"}},
	} {
		t.Run(check.name, func(t *testing.T) {
			probe := check.probe
			want := append([]string{"/bin/sh", "/etc/coturn/base/probe.sh", check.name}, check.ports...)
			if probe == nil || probe.Exec == nil || !reflect.DeepEqual(probe.Exec.Command, want) {
				t.Fatalf("expected %v, got %+v", want, probe)
			}
			if probe.PeriodSeconds != check.period || probe.TimeoutSeconds <= 0 ||
				probe.TimeoutSeconds >= probe.PeriodSeconds || probe.FailureThreshold <= 0 {
				t.Errorf("unexpected probe timings: %+v", probe)
			}
			grace := probe.TerminationGracePeriodSeconds
			if check.name == "readiness" {
				if grace != nil {
					t.Error("readiness must not set a termination grace period")
				}
			} else if grace == nil || *grace < 1 || *grace > 30 {
				t.Error("startup and liveness must have a short termination grace period")
			}
		})
	}
}

func TestLivekitCoturnTLSListenerUsesContainerPort(t *testing.T) {
	args := append(append([]string{}, coturnTestValues...), "coturn.tlsPort=443", "coturn.tlsContainerPort=5350")
	var deployment appsv1.Deployment
	var config corev1.ConfigMap
	var service corev1.Service
	var policy ciliumNetworkPolicy
	readLivekitTemplate(t, "templates/coturn-deployment.yaml", &deployment, args...)
	readLivekitTemplate(t, "templates/coturn-configmap.yaml", &config, args...)
	readLivekitTemplate(t, "templates/turn-service.yaml", &service, args...)
	readLivekitTemplate(t, "templates/coturn-networkpolicy.yaml", &policy, args...)
	if ports := deployment.Spec.Template.Spec.Containers[0].Ports; !slices.ContainsFunc(ports, func(port corev1.ContainerPort) bool {
		return port.Name == "turn-tls" && port.ContainerPort == 5350 && port.Protocol == corev1.ProtocolTCP
	}) {
		t.Errorf("expected a named TLS container port on TCP 5350, got %+v", ports)
	}
	if !strings.Contains(config.Data["turnserver.conf"], "\ntls-listening-port=5350\n") {
		t.Error("coturn must listen for TLS on 5350")
	}
	if p := service.Spec.Ports[0]; p.Port != 443 || p.TargetPort.String() != "turn-tls" {
		t.Errorf("TLS service must map 443 to turn-tls: %+v", p)
	}
	if p := policy.Spec.Ingress[0].ToPorts[0].Ports[0]; p.Port != "5350" || p.Protocol != "TCP" {
		t.Errorf("coturn TLS ingress must allow TCP 5350: %+v", p)
	}
	rtc := renderLivekitConfigYAML(t, args...)["rtc"].(map[string]any)
	servers := rtc["turn_servers"].([]any)
	if !slices.ContainsFunc(servers, func(server any) bool {
		entry := server.(map[string]any)
		return entry["protocol"] == "tls" && entry["port"] == 443
	}) {
		t.Errorf("expected the SFU to advertise TURN/TLS on port 443, got %v", servers)
	}
}

func TestLivekitCoturnRelayCapacity(t *testing.T) {
	for _, test := range []struct {
		name                  string
		overrides             []string
		min, max, total, user string
	}{
		{"default", nil, "49152", "57343", "8192", "16"},
		{"custom", []string{"coturn.relayPortMin=40000", "coturn.relayPortMax=40127", "coturn.userQuota=4"}, "40000", "40127", "128", "4"},
	} {
		t.Run(test.name, func(t *testing.T) {
			args := append(append([]string{}, coturnTestValues...), test.overrides...)
			var config corev1.ConfigMap
			readLivekitTemplate(t, "templates/coturn-configmap.yaml", &config, args...)
			conf := "\n" + config.Data["turnserver.conf"]
			for key, value := range map[string]string{
				"min-port": test.min, "max-port": test.max, "total-quota": test.total, "user-quota": test.user,
			} {
				if !strings.Contains(conf, "\n"+key+"="+value+"\n") {
					t.Errorf("expected %s=%s", key, value)
				}
			}
			for template, direction := range map[string]string{
				"templates/coturn-networkpolicy.yaml": "ingress",
				"templates/networkpolicy.yaml":        "egress",
			} {
				var policy ciliumNetworkPolicy
				readLivekitTemplate(t, template, &policy, args...)
				rules := policy.Spec.Ingress
				if direction == "egress" {
					rules = policy.Spec.Egress
				}
				found := false
				for _, rule := range rules {
					for _, group := range rule.ToPorts {
						for _, port := range group.Ports {
							found = found || (port.Port == test.min && strconv.Itoa(port.EndPort) == test.max && port.Protocol == "UDP")
						}
					}
				}
				if !found {
					t.Errorf("%s %s must allow UDP %s-%s", template, direction, test.min, test.max)
				}
			}
		})
	}
}

func TestLivekitCoturnRejectsPortsInsideRelayRange(t *testing.T) {
	for _, test := range []struct {
		name      string
		overrides []string
	}{
		{"udpPort", []string{"coturn.relayPortMin=31078"}},
		{"nodePort", []string{"coturn.relayPortMin=31079", "coturn.nodePort=31079"}},
		{"tlsContainerPort", []string{"coturn.tlsContainerPort=49152"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			args := append(append([]string{}, coturnTestValues...), test.overrides...)
			out, err := renderLivekitChart(t, args...)
			if err == nil || !strings.Contains(out, "coturn."+test.name+" must be outside the relay range") {
				t.Fatalf("expected a relay range error for %s, got %v", test.name, err)
			}
		})
	}
}

func TestLivekitCoturnRejectsOneContainerPortForBothListeners(t *testing.T) {
	args := append(append([]string{}, coturnTestValues...), "coturn.tlsContainerPort=31078")
	out, err := renderLivekitChart(t, args...)
	if err == nil || !strings.Contains(out, "coturn.tlsContainerPort must differ from coturn.udpPort") {
		t.Fatalf("expected a listener port error, got %v", err)
	}
}

func TestLivekitCoturnLimitsTheDrainToOneDay(t *testing.T) {
	args := append(append([]string{}, coturnTestValues...), "coturn.terminationGracePeriodSeconds=86401")
	out, err := renderLivekitChart(t, args...)
	if err == nil || !strings.Contains(out, "coturn.terminationGracePeriodSeconds must be an integer in 1-86400") {
		t.Fatalf("expected a grace period error, got %v", err)
	}
}

func TestLivekitCoturnResourcesMatchTheirSchemas(t *testing.T) {
	validate := livekitSchemaValidator(t)
	for key, object := range renderLivekitObjects(t, coturnTestValues...) {
		if err := validate(object); err != nil {
			t.Errorf("%s: %v", key, err)
		}
	}
}

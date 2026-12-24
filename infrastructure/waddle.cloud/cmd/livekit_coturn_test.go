package cmd

import (
	"io"
	"reflect"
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

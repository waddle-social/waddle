package cmd

import (
	"fmt"
	"io"
	"maps"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"
)

func TestLivekitChartRequiresReleaseValues(t *testing.T) {
	for _, field := range []string{
		"turn.secretName",
		"livekit.rtc.tcp_port", "livekit.rtc.udp_port",
		"livekit.turn.domain", "livekit.turn.udp_port",
		"livekit.turn.relay_range_start", "livekit.turn.relay_range_end",
		"nodePorts.rtc.tcp", "nodePorts.rtc.udp", "nodePorts.turnUdp.udp",
	} {
		t.Run(field, func(t *testing.T) {
			// Helm removes values overridden with null.
			out, err := renderLivekitChart(t, field+"=null")
			if err == nil || !strings.Contains(out, field) {
				t.Fatalf("expected render failure naming %s, got %v:\n%s", field, err, out)
			}
		})
	}
}

func TestLivekitSignalingAnnotationsAreOptional(t *testing.T) {
	for _, test := range []struct {
		name      string
		overrides []string
		want      map[string]string
	}{
		{name: "neither"},
		{"host only", []string{"signaling.host=sfu.example"}, map[string]string{"waddle.social/signaling-host": "sfu.example"}},
		{"TLS secret only", []string{"signaling.tlsSecretName=sfu-tls"}, map[string]string{"waddle.social/signaling-tls-secret": "sfu-tls"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			out, err := renderLivekitTemplate(t, "templates/service.yaml", test.overrides...)
			if err != nil {
				t.Fatalf("render signaling Service: %v\n%s", err, out)
			}
			var service struct {
				Metadata struct {
					Annotations map[string]string `yaml:"annotations"`
				} `yaml:"metadata"`
			}
			if err := yaml.Unmarshal([]byte(out), &service); err != nil {
				t.Fatalf("decode signaling Service: %v\n%s", err, out)
			}
			if got := service.Metadata.Annotations; !maps.Equal(got, test.want) {
				t.Fatalf("Service annotations = %v, want %v", got, test.want)
			}
		})
	}
}

func TestLivekitChartRejectsUnscopedNames(t *testing.T) {
	for _, test := range []struct {
		name     string
		release  string
		override string
		message  string
	}{
		{"fullname override", "tenant-a", "fullnameOverride=fixed", "fullnameOverride"},
		{"service account override", "tenant-a", "serviceAccount.name=fixed", "serviceAccount.name"},
		{"default service account", "default", "", "default ServiceAccount"},
		{"RTC suffix", "tenant-a-rtc", "", "release name"},
		{"TURN suffix", "tenant-a-turn", "", "release name"},
		{"TURN UDP suffix", "tenant-a-turn-udp", "", "release name"},
		{"store suffix", "tenant-a-store", "", "release name"},
		{"sentinel suffix", "tenant-a-store-sentinel", "", "release name"},
		{"store connection suffix", "tenant-a-store-connection", "", "release name"},
	} {
		t.Run(test.name, func(t *testing.T) {
			args := []string{"-f", "testdata/livekit-sfu/tenant-a.yaml"}
			if test.override != "" {
				args = append(args, "--set", test.override)
			}
			out, err := renderLivekitRelease(t, test.release, args...)
			if err == nil || !strings.Contains(out, test.message) {
				t.Fatalf("expected failure naming %s, got %v:\n%s", test.message, err, out)
			}
		})
	}
}

type livekitResourceName struct {
	kind, namespace, name string
}

type livekitReleaseInventory struct {
	namespace                   string
	coturnPod, coturnPolicy     map[string]string
	coturnServices, coturnPeers []map[string]string
	resources                   []livekitResourceName
	podLabels, policySelector   map[string]string
	nodePorts                   []int
	hosts                       []string
	tlsSecrets                  []string
	relayStart                  int
	relayEnd                    int
	// With the store on: its pods' labels, what its policy covers and admits,
	// the Secret with its passwords and the name its sentinels watch.
	storePods                 []map[string]string
	storePolicy               map[string]string
	storeAdmits               []map[string]string
	storeSecret, storePrimary string
}

// Inspect the rendered resources and LiveKit config, not just input values.
// The signaling annotations describe the externally managed HTTPS endpoint.
func inventoryLivekitRelease(t *testing.T, manifest, releaseNamespace string) livekitReleaseInventory {
	t.Helper()
	inventory := livekitReleaseInventory{namespace: releaseNamespace}
	decoder := yaml.NewDecoder(strings.NewReader(manifest))
	for {
		var resource struct {
			Kind     string `yaml:"kind"`
			Metadata struct {
				Name        string            `yaml:"name"`
				Namespace   string            `yaml:"namespace"`
				Labels      map[string]string `yaml:"labels"`
				Annotations map[string]string `yaml:"annotations"`
			} `yaml:"metadata"`
			Data map[string]string `yaml:"data"`
			Spec struct {
				Selector         yaml.Node           `yaml:"selector"`
				Egress           []livekitPolicyRule `yaml:"egress"`
				EndpointSelector struct {
					MatchLabels map[string]string `yaml:"matchLabels"`
				} `yaml:"endpointSelector"`
				Ingress []struct {
					FromEndpoints []struct {
						MatchLabels map[string]string `yaml:"matchLabels"`
					} `yaml:"fromEndpoints"`
				} `yaml:"ingress"`
				Ports []struct {
					NodePort int `yaml:"nodePort"`
				} `yaml:"ports"`
				Template struct {
					Metadata struct {
						Labels map[string]string `yaml:"labels"`
					} `yaml:"metadata"`
					Spec struct {
						Volumes []struct {
							Name   string `yaml:"name"`
							Secret struct {
								Name string `yaml:"secretName"`
							} `yaml:"secret"`
						} `yaml:"volumes"`
					} `yaml:"spec"`
				} `yaml:"template"`
			} `yaml:"spec"`
		}
		if err := decoder.Decode(&resource); err == io.EOF {
			break
		} else if err != nil {
			t.Fatalf("decode manifest: %v\n%s", err, manifest)
		}
		if resource.Kind == "" {
			continue
		}
		if resource.Metadata.Name == "" {
			t.Fatalf("rendered %s has no name", resource.Kind)
		}
		namespace := resource.Metadata.Namespace
		if namespace == "" {
			namespace = releaseNamespace
		}
		inventory.resources = append(inventory.resources, livekitResourceName{resource.Kind, namespace, resource.Metadata.Name})
		if strings.HasPrefix(resource.Metadata.Labels["app.kubernetes.io/component"], "store") {
			switch resource.Kind {
			case "StatefulSet":
				inventory.storePods = append(inventory.storePods, resource.Spec.Template.Metadata.Labels)
			case "CiliumNetworkPolicy":
				inventory.storePolicy = resource.Spec.EndpointSelector.MatchLabels
				for _, rule := range resource.Spec.Ingress {
					if len(rule.FromEndpoints) == 0 {
						t.Fatalf("a rule of %s admits everyone", resource.Metadata.Name)
					}
					for _, from := range rule.FromEndpoints {
						inventory.storeAdmits = append(inventory.storeAdmits, from.MatchLabels)
					}
				}
			case "ConfigMap":
				if secret := resource.Data["secretName"]; secret != "" {
					inventory.storeSecret = secret
					var redis struct {
						Primary string `yaml:"sentinel_master_name"`
					}
					if err := yaml.Unmarshal([]byte(resource.Data["redis.yaml"]), &redis); err != nil {
						t.Fatalf("decode store connection: %v", err)
					}
					inventory.storePrimary = redis.Primary
				}
			}
			continue
		}
		if resource.Metadata.Labels["app.kubernetes.io/component"] == "coturn" {
			switch resource.Kind {
			case "Deployment":
				inventory.coturnPod = resource.Spec.Template.Metadata.Labels
				for _, volume := range resource.Spec.Template.Spec.Volumes {
					if volume.Name == "tls" {
						inventory.tlsSecrets = append(inventory.tlsSecrets, volume.Secret.Name)
					}
				}
			case "CiliumNetworkPolicy":
				inventory.coturnPolicy = resource.Spec.EndpointSelector.MatchLabels
				for _, rule := range resource.Spec.Egress {
					for _, peer := range rule.ToEndpoints {
						inventory.coturnPeers = append(inventory.coturnPeers, peer.MatchLabels)
					}
				}
			}
			continue
		}
		switch resource.Kind {
		case "Service":
			if strings.HasSuffix(resource.Metadata.Name, "-turn") || strings.HasSuffix(resource.Metadata.Name, "-turn-udp") {
				var selector map[string]string
				if err := resource.Spec.Selector.Decode(&selector); err != nil {
					t.Fatalf("decode TURN Service selector: %v", err)
				}
				inventory.coturnServices = append(inventory.coturnServices, selector)
			}
			if host := resource.Metadata.Annotations["waddle.social/signaling-host"]; host != "" {
				inventory.hosts = append(inventory.hosts, host)
			}
			if secret := resource.Metadata.Annotations["waddle.social/signaling-tls-secret"]; secret != "" {
				inventory.tlsSecrets = append(inventory.tlsSecrets, secret)
			}
			for _, port := range resource.Spec.Ports {
				if port.NodePort != 0 {
					inventory.nodePorts = append(inventory.nodePorts, port.NodePort)
				}
			}
		case "ConfigMap":
			var config struct {
				RTC struct {
					TURNServers []struct {
						Host string `yaml:"host"`
					} `yaml:"turn_servers"`
				} `yaml:"rtc"`
				Turn struct {
					Domain string `yaml:"domain"`
					Start  int    `yaml:"relay_range_start"`
					End    int    `yaml:"relay_range_end"`
				} `yaml:"turn"`
			}
			if err := yaml.Unmarshal([]byte(resource.Data["config.yaml"]), &config); err != nil {
				t.Fatalf("decode LiveKit config: %v", err)
			}
			if len(config.RTC.TURNServers) == 2 && config.RTC.TURNServers[0].Host == config.RTC.TURNServers[1].Host {
				inventory.hosts = append(inventory.hosts, config.RTC.TURNServers[0].Host)
			} else {
				inventory.hosts = append(inventory.hosts, config.Turn.Domain)
			}
			inventory.relayStart, inventory.relayEnd = config.Turn.Start, config.Turn.End
		case "CiliumNetworkPolicy":
			inventory.policySelector = resource.Spec.EndpointSelector.MatchLabels
		case "Deployment":
			inventory.podLabels = resource.Spec.Template.Metadata.Labels
			for _, volume := range resource.Spec.Template.Spec.Volumes {
				if volume.Name == "turn-cert" {
					if volume.Secret.Name == "" {
						t.Fatal("TURN TLS volume has no Secret name")
					}
					inventory.tlsSecrets = append(inventory.tlsSecrets, volume.Secret.Name)
				}
			}
		}
	}
	// The fixtures use every listener, both certificates, and a generated
	// Secret. A missing resource or field must not make the check vacuous.
	if len(inventory.policySelector) == 0 || !policySelects(inventory.policySelector, inventory.podLabels) {
		t.Fatalf("missing or incorrect SFU policy selector %v for pod %v", inventory.policySelector, inventory.podLabels)
	}
	want := 9
	if inventory.storePods != nil {
		want += 7
	}
	if inventory.coturnPod != nil {
		want += 3
		peerLabels := maps.Clone(inventory.podLabels)
		peerLabels["k8s:io.kubernetes.pod.namespace"] = releaseNamespace
		if len(inventory.coturnPolicy) == 0 || !policySelects(inventory.coturnPolicy, inventory.coturnPod) ||
			len(inventory.coturnPeers) != 1 || !maps.Equal(inventory.coturnPeers[0], peerLabels) ||
			len(inventory.coturnServices) != 2 || policySelects(inventory.policySelector, inventory.coturnPod) {
			t.Fatalf("incomplete coturn policy or service inventory: %+v", inventory)
		}
		for _, selector := range inventory.coturnServices {
			if len(selector) == 0 || !policySelects(selector, inventory.coturnPod) || policySelects(selector, inventory.podLabels) {
				t.Fatalf("incorrect coturn service selector: %v", selector)
			}
		}
	} else if inventory.relayStart <= 0 || inventory.relayEnd < inventory.relayStart {
		t.Fatalf("invalid embedded TURN relay range: %+v", inventory)
	}
	if len(inventory.resources) != want || len(inventory.nodePorts) != 3 || len(inventory.hosts) != 2 || inventory.hosts[1] == "" || len(inventory.tlsSecrets) != 2 {
		t.Fatalf("incomplete release inventory: %+v", inventory)
	}
	for i, host := range inventory.hosts {
		inventory.hosts[i] = strings.ToLower(strings.TrimSuffix(host, "."))
	}
	return inventory
}

func policySelects(selector, labels map[string]string) bool {
	for key, value := range selector {
		if actual, ok := labels[key]; !ok || actual != value {
			return false
		}
	}
	return true
}

func livekitDuplicate[T comparable](a, b []T) (T, bool) {
	seen := make(map[T]bool)
	for _, values := range [][]T{a, b} {
		for _, value := range values {
			if seen[value] {
				return value, true
			}
			seen[value] = true
		}
	}
	var zero T
	return zero, false
}

// checkLivekitStoreReach fails if the policy of owner's store covers or admits
// a pod of the other release.
func checkLivekitStoreReach(owner, other livekitReleaseInventory) error {
	for _, pod := range append([]map[string]string{other.podLabels}, other.storePods...) {
		if owner.storePods != nil && policySelects(owner.storePolicy, pod) {
			return fmt.Errorf("store network policy selects the other release's pod")
		}
		for _, admitted := range owner.storeAdmits {
			if policySelects(admitted, pod) {
				return fmt.Errorf("store admits the other release's pod %v", pod)
			}
		}
	}
	return nil
}

func checkLivekitReleaseClashes(a, b livekitReleaseInventory) error {
	if name, clash := livekitDuplicate(a.resources, b.resources); clash {
		return fmt.Errorf("resource name clash: %v", name)
	}
	if a.namespace == b.namespace && (policySelects(a.policySelector, b.podLabels) || policySelects(b.policySelector, a.podLabels)) {
		return fmt.Errorf("SFU network policy selects the other release's pod")
	}
	for _, pair := range [][2]livekitReleaseInventory{{a, b}, {b, a}} {
		owner, other := pair[0], pair[1]
		if owner.namespace == other.namespace {
			if err := checkLivekitStoreReach(owner, other); err != nil {
				return err
			}
			if owner.coturnPod != nil && other.coturnPod != nil {
				if policySelects(owner.coturnPolicy, other.coturnPod) {
					return fmt.Errorf("coturn policy selects the other release's pod")
				}
				for _, selector := range owner.coturnServices {
					if policySelects(selector, other.coturnPod) {
						return fmt.Errorf("TURN Service selects the other release's pod")
					}
				}
			}
		}
		otherPeer := maps.Clone(other.podLabels)
		otherPeer["k8s:io.kubernetes.pod.namespace"] = other.namespace
		for _, selector := range owner.coturnPeers {
			if policySelects(selector, otherPeer) {
				return fmt.Errorf("coturn policy admits the other release's SFU")
			}
		}
	}
	if a.storeSecret != "" && a.storeSecret == b.storeSecret {
		return fmt.Errorf("store Secret clash: %s", a.storeSecret)
	}
	if port, clash := livekitDuplicate(a.nodePorts, b.nodePorts); clash {
		return fmt.Errorf("NodePort clash: %d", port)
	}
	if a.relayStart > 0 && b.relayStart > 0 && a.relayStart <= b.relayEnd && b.relayStart <= a.relayEnd {
		return fmt.Errorf("TURN relay range clash: %d-%d overlaps %d-%d", a.relayStart, a.relayEnd, b.relayStart, b.relayEnd)
	}
	if host, clash := livekitDuplicate(a.hosts, b.hosts); clash {
		return fmt.Errorf("hostname clash: %s", host)
	}
	if secret, clash := livekitDuplicate(a.tlsSecrets, b.tlsSecrets); clash {
		return fmt.Errorf("TLS secret name clash: %s", secret)
	}
	return nil
}

func renderLivekitFixture(t *testing.T, release, fixture string, overrides ...string) livekitReleaseInventory {
	t.Helper()
	return renderLivekitFixtureInNamespace(t, release, livekitTestNamespace, fixture, overrides...)
}

func renderLivekitFixtureInNamespace(t *testing.T, release, namespace, fixture string, overrides ...string) livekitReleaseInventory {
	t.Helper()
	args := []string{"-f", "testdata/livekit-sfu/" + fixture + ".yaml", "--namespace", namespace}
	for _, override := range overrides {
		args = append(args, "--set", override)
	}
	out, err := renderLivekitRelease(t, release, args...)
	if err != nil {
		t.Fatalf("render %s: %v\n%s", release, err, out)
	}
	return inventoryLivekitRelease(t, out, namespace)
}

func TestLivekitReleasesDoNotClash(t *testing.T) {
	// These names used to resolve to the same fullname. They now have
	// separate Services, Deployments, ConfigMaps, Secrets and accounts.
	a := renderLivekitFixture(t, "tenant-a", "tenant-a")
	b := renderLivekitFixture(t, "tenant-a-livekit-sfu", "tenant-b")
	if err := checkLivekitReleaseClashes(a, b); err != nil {
		t.Fatal(err)
	}
	t.Run("coturn", func(t *testing.T) {
		a := renderLivekitFixture(t, "tenant-a", "tenant-a", coturnTestValues...)
		for _, test := range []struct{ release, namespace string }{
			{"tenant-b", livekitTestNamespace},
			{"tenant-a", "other-namespace"},
		} {
			overrides := append(append([]string{}, coturnTestValues...),
				"coturn.host=turn.b.example", "coturn.udpPort=30479", "coturn.nodePort=30479",
				"coturn.peerIP=192.0.2.20", "coturn.auth.existingSecret=turn-b-auth")
			b := renderLivekitFixtureInNamespace(t, test.release, test.namespace, "tenant-b", overrides...)
			if a.coturnPod == nil || b.coturnPod == nil {
				t.Fatal("expected both coturn deployments")
			}
			if err := checkLivekitReleaseClashes(a, b); err != nil {
				t.Fatal(err)
			}
		}
	})
	for _, test := range []struct {
		name, release, want string
		overrides           []string
	}{
		{"resource", "tenant-a", "resource name", nil},
		{"node port", "tenant-b", "NodePort clash: 30881", []string{"livekit.rtc.udp_port=30881", "nodePorts.rtc.udp=30881"}},
		{"relay range", "tenant-b", "TURN relay range", []string{"livekit.turn.relay_range_start=44999"}},
		{"TURN domain", "tenant-b", "hostname clash: turn.a.example", []string{"livekit.turn.domain=turn.a.example"}},
		{"TURN TLS secret", "tenant-b", "TLS secret name clash: turn-a-tls", []string{"turn.secretName=turn-a-tls"}},
		{"signaling hostname", "tenant-b", "hostname clash: sfu.a.example", []string{"signaling.host=sfu.a.example"}},
		{"signaling TLS secret", "tenant-b", "TLS secret name clash: sfu-a-tls", []string{"signaling.tlsSecretName=sfu-a-tls"}},
		{"signaling hostname matches TURN domain", "tenant-b", "hostname clash: turn.a.example", []string{"signaling.host=turn.a.example"}},
		{"TURN TLS secret matches signaling TLS secret", "tenant-b", "TLS secret name clash: sfu-a-tls", []string{"turn.secretName=sfu-a-tls"}},
	} {
		t.Run(test.name, func(t *testing.T) {
			other := renderLivekitFixture(t, test.release, "tenant-b", test.overrides...)
			err := checkLivekitReleaseClashes(a, other)
			if err == nil || !strings.Contains(err.Error(), test.want) {
				t.Fatalf("wanted %q, got %v", test.want, err)
			}
		})
	}
}

func TestLivekitReleaseNamesFitWithSuffixes(t *testing.T) {
	release := strings.Repeat("a", 53)
	inventory := renderLivekitFixture(t, release, "tenant-a")
	for _, resource := range inventory.resources {
		if resource.name != release && !strings.HasPrefix(resource.name, release+"-") {
			t.Fatalf("resource name is not release-scoped: %v", resource)
		}
		if len(resource.name) > 63 {
			t.Fatalf("resource name exceeds 63 characters: %v", resource)
		}
	}
}

func TestLivekitReleaseNamesRemainStrings(t *testing.T) {
	// A DNS label can also be a YAML boolean. Kubernetes requires string
	// names, name references and selector labels, not coerced YAML scalars.
	out, err := renderLivekitRelease(t, "true", "-f", "testdata/livekit-sfu/tenant-a.yaml", "--set-string", "nameOverride=true", "--set-string", "turn.secretName=true")
	if err != nil {
		t.Fatalf("render release: %v\n%s", err, out)
	}
	var checkStrings func(any)
	checkStrings = func(value any) {
		switch value := value.(type) {
		case map[string]any:
			for key, field := range value {
				switch key {
				case "name", "secretName", "serviceAccountName", "app.kubernetes.io/name", "app.kubernetes.io/instance":
					if _, ok := field.(string); !ok {
						t.Errorf("%s = %v (%T), want string", key, field, field)
					}
				}
				checkStrings(field)
			}
		case []any:
			for _, item := range value {
				checkStrings(item)
			}
		}
	}
	decoder := yaml.NewDecoder(strings.NewReader(out))
	for {
		var resource map[string]any
		if err := decoder.Decode(&resource); err == io.EOF {
			break
		} else if err != nil {
			t.Fatal(err)
		}
		checkStrings(resource)
	}
}

func TestLivekitRejectsInvalidRelayRange(t *testing.T) {
	for _, override := range []string{
		"livekit.turn.relay_range_start=45000",
		"livekit.turn.relay_range_end=65536",
	} {
		t.Run(override, func(t *testing.T) {
			out, err := renderLivekitRelease(t, "tenant-a", "-f", "testdata/livekit-sfu/tenant-a.yaml", "--set", override)
			if err == nil || !strings.Contains(out, "must form an ordered range within 1-65535") {
				t.Fatalf("expected invalid relay range failure, got %v:\n%s", err, out)
			}
		})
	}
}

func TestLivekitAllowsExplicitRTCUDPRange(t *testing.T) {
	// The RTC NodePort Service can expose TCP only, with UDP bound directly
	// to a port range on the host. Disabling a listener must be explicit.
	out, err := renderLivekitChart(t,
		"podHostNetwork=true",
		"networkPolicy.enabled=false",
		"livekit.rtc.udp_port=0",
		"nodePorts.rtc.udp=null",
		"livekit.rtc.port_range_start=50000",
		"livekit.rtc.port_range_end=51000",
	)
	if err != nil {
		t.Fatalf("render host-network RTC UDP range: %v\n%s", err, out)
	}
}

// livekitProductionArgs are the Helm flags that render the chart with the
// production release's values.
func livekitProductionArgs(t *testing.T) []string {
	t.Helper()
	hr := readYAML[struct {
		Spec struct {
			Values map[string]any `yaml:"values"`
		} `yaml:"spec"`
	}](t, gitOpsPath("livekit-sfu", "helmrelease.yaml"))
	values, err := yaml.Marshal(hr.Spec.Values)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "production-values.yaml")
	if err := os.WriteFile(path, values, 0o600); err != nil {
		t.Fatal(err)
	}
	// Flux supplies the signer key from valuesFrom; do not read live secrets.
	return []string{"-f", path, "--set", "webhook.apiKey=test-webhook-key"}
}

func TestLivekitProductionValuesRender(t *testing.T) {
	out, err := renderLivekitRelease(t, "livekit-sfu", livekitProductionArgs(t)...)
	if err != nil {
		t.Fatalf("render production values: %v\n%s", err, out)
	}
	// Production is upgraded in place: the names must not change, or Helm
	// replaces the resources and orphans the old ones. Helm supplies the
	// namespace at install, so the rendered resources carry none.
	validate := livekitSchemaValidator(t)
	var got []livekitResourceName
	decoder := yaml.NewDecoder(strings.NewReader(out))
	for {
		var resource map[string]any
		if err := decoder.Decode(&resource); err == io.EOF {
			break
		} else if err != nil {
			t.Fatalf("decode production render: %v", err)
		}
		if resource == nil {
			continue
		}
		if err := validate(resource); err != nil {
			t.Fatalf("%s schema validation: %v", resource["kind"], err)
		}
		metadata, _ := resource["metadata"].(map[string]any)
		kind, _ := resource["kind"].(string)
		namespace, _ := metadata["namespace"].(string)
		name, _ := metadata["name"].(string)
		// The store is new in production, and the name of its scripts'
		// ConfigMap follows their content. cmd/livekit_store_test.go covers it.
		if strings.HasPrefix(name, "livekit-sfu-store") {
			continue
		}
		got = append(got, livekitResourceName{kind, namespace, name})
	}
	want := []livekitResourceName{
		{"CiliumNetworkPolicy", "", "livekit-sfu-policy"},
		{"CiliumNetworkPolicy", "", "livekit-sfu-turn"},
		{"ConfigMap", "", "livekit-sfu"},
		{"ConfigMap", "", "livekit-sfu-turn"},
		{"Deployment", "", "livekit-sfu"},
		{"Deployment", "", "livekit-sfu-turn"},
		{"Service", "", "livekit-sfu"},
		{"Service", "", "livekit-sfu-rtc"},
		{"Service", "", "livekit-sfu-turn"},
		{"Service", "", "livekit-sfu-turn-udp"},
		{"ServiceAccount", "", "livekit-sfu"},
	}
	sort.Slice(got, func(i, j int) bool {
		return got[i].kind+"/"+got[i].name < got[j].kind+"/"+got[j].name
	})
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("production resource names changed:\n got %v\nwant %v", got, want)
	}
}

// A numeric or boolean value must still render as a string annotation.
func TestLivekitSignalingAnnotationsAreStrings(t *testing.T) {
	out, err := renderLivekitTemplate(t, "templates/service.yaml", "signaling.host=123", "signaling.tlsSecretName=true")
	if err != nil {
		t.Fatalf("render: %v\n%s", err, out)
	}
	for _, line := range []string{`waddle.social/signaling-host: "123"`, `waddle.social/signaling-tls-secret: "true"`} {
		if !strings.Contains(out, line) {
			t.Fatalf("want %s in:\n%s", line, out)
		}
	}
}

// Each configured service opens just its own destination and TCP port.
// The media rule must never serve as a blanket webhook allowance.
func TestLivekitPolicyEgress(t *testing.T) {
	for _, tc := range []struct {
		name      string
		overrides []string
		want      []string
	}{
		{"no companions", nil, nil},
		{"cluster server and store", []string{
			"webhook.enabled=true", "webhook.apiKey=test",
			"webhook.urls={http://chat.sandbox.svc.cluster.local:3100/api/v1/livekit/webhook}",
			"store.enabled=true", "store.auth.existingSecret=store-auth",
		}, []string{
			"chat/sandbox:3100", "livekit-sfu/store-sentinel:26379", "livekit-sfu/store:6379",
		}},
		{"remote server", []string{
			"webhook.enabled=true", "webhook.apiKey=test",
			"webhook.urls={https://chat.example.org/api/v1/livekit/webhook}",
		}, []string{"chat.example.org:443"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			out, err := renderLivekitTemplate(t, "templates/networkpolicy.yaml", tc.overrides...)
			if err != nil {
				t.Fatalf("render policy: %v\n%s", err, out)
			}
			var policy ciliumNetworkPolicy
			if err := yaml.Unmarshal([]byte(out), &policy); err != nil {
				t.Fatal(err)
			}
			var got []string
			for _, rule := range policy.Spec.Egress {
				if len(rule.ToPorts) != 1 || len(rule.ToPorts[0].Ports) == 0 {
					t.Fatalf("unrestricted egress: %+v", rule)
				}
				for _, p := range rule.ToPorts[0].Ports {
					if p.Protocol != "TCP" {
						continue
					}
					if len(rule.ToEntities) > 0 {
						if p.Port != "30881" {
							t.Errorf("unexpected entity egress on %s/TCP", p.Port)
						}
						continue
					}
					for _, ep := range rule.ToEndpoints {
						labels := ep.MatchLabels
						instance := labels["k8s:app.kubernetes.io/instance"]
						switch {
						case labels["k8s:app.kubernetes.io/name"] == "waddle-server":
							got = append(got, instance+"/"+labels["k8s:io.kubernetes.pod.namespace"]+":"+p.Port)
						case labels["k8s:app.kubernetes.io/name"] == "livekit-sfu-store":
							got = append(got, instance+"/"+labels["k8s:app.kubernetes.io/component"]+":"+p.Port)
						default:
							t.Errorf("unknown TCP target %v", labels)
						}
					}
					for _, dns := range rule.ToFQDNs {
						got = append(got, dns.MatchName+":"+p.Port)
					}
				}
			}
			sort.Strings(got)
			if !reflect.DeepEqual(got, tc.want) {
				t.Fatalf("TCP destinations %v, want %v", got, tc.want)
			}
		})
	}
}

func TestLivekitPolicyRejectsUnenforceableSettings(t *testing.T) {
	for _, tc := range []struct {
		want      string
		overrides []string
	}{
		{"podHostNetwork", []string{"podHostNetwork=true"}},
		{"podLabels", []string{`podLabels.app\.kubernetes\.io/instance=other`}},
		{"webhook.urls", []string{"webhook.enabled=true", "webhook.apiKey=test", "webhook.urls={http://public.example.org/hook}"}},
		{"webhook.urls", []string{"webhook.enabled=true", "webhook.apiKey=test", "webhook.urls={https://*.example.org/hook}"}},
	} {
		out, err := renderLivekitChart(t, tc.overrides...)
		if err == nil || !strings.Contains(out, tc.want) {
			t.Fatalf("expected rejection naming %s for %v, got %v:\n%s", tc.want, tc.overrides, err, out)
		}
	}
}

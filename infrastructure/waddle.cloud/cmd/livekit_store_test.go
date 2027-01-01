package cmd

import (
	"io"
	"maps"
	"os"
	"os/exec"
	"reflect"
	"slices"
	"strings"
	"testing"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	"k8s.io/apimachinery/pkg/runtime"
	k8syaml "k8s.io/apimachinery/pkg/util/yaml"
)

var livekitStoreOn = []string{"store.enabled=true", "store.auth.existingSecret=tenant-a-store-auth"}

// renderLivekitObjects renders tenant-a and returns its resources by kind and
// name, with anything that is not a Kubernetes object left out.
func renderLivekitObjects(t *testing.T, overrides ...string) map[string]map[string]any {
	t.Helper()
	return renderLivekitObjectsOf(t, livekitChartPath, overrides...)
}

func renderLivekitObjectsOf(t *testing.T, chart string, overrides ...string) map[string]map[string]any {
	t.Helper()
	args := []string{"-f", "testdata/livekit-sfu/tenant-a.yaml"}
	for _, override := range overrides {
		args = append(args, "--set", override)
	}
	out, err := renderLivekitReleaseOf(t, chart, "tenant-a", args...)
	if err != nil {
		t.Fatalf("render %v: %v\n%s", overrides, err, out)
	}
	return livekitObjects(t, out)
}

// livekitObjects reads a render into its resources by kind and name.
func livekitObjects(t *testing.T, manifest string) map[string]map[string]any {
	t.Helper()
	objects := map[string]map[string]any{}
	decoder := k8syaml.NewYAMLOrJSONDecoder(strings.NewReader(manifest), 4096)
	for {
		var object map[string]any
		if err := decoder.Decode(&object); err == io.EOF {
			return objects
		} else if err != nil {
			t.Fatalf("decode render: %v", err)
		}
		if object != nil {
			objects[object["kind"].(string)+"/"+object["metadata"].(map[string]any)["name"].(string)] = object
		}
	}
}

// livekitObject converts one rendered resource to its Kubernetes type.
func livekitObject[T any](t *testing.T, objects map[string]map[string]any, key string) T {
	t.Helper()
	var typed T
	object, ok := objects[key]
	if !ok {
		t.Fatalf("no %s in %v", key, slices.Sorted(maps.Keys(objects)))
	}
	if err := runtime.DefaultUnstructuredConverter.FromUnstructuredWithValidation(object, &typed, true); err != nil {
		t.Fatalf("decode %s: %v", key, err)
	}
	return typed
}

func TestLivekitStoreRunsAPrimaryAReplicaAndThreeSentinels(t *testing.T) {
	objects := renderLivekitObjects(t, livekitStoreOn...)
	for name, replicas := range map[string]int32{"tenant-a-store": 2, "tenant-a-store-sentinel": 3} {
		set := livekitObject[appsv1.StatefulSet](t, objects, "StatefulSet/"+name)
		if *set.Spec.Replicas != replicas {
			t.Errorf("%s has %d replicas, want %d", name, *set.Spec.Replicas, replicas)
		}
		// The pods find each other while none of them is ready yet, and each
		// waits for another one: they must start together and be in DNS early.
		if set.Spec.PodManagementPolicy != appsv1.ParallelPodManagement {
			t.Errorf("%s starts its pods one at a time", name)
		}
		service := livekitObject[corev1.Service](t, objects, "Service/"+set.Spec.ServiceName)
		if service.Name != name || service.Spec.ClusterIP != "None" || !service.Spec.PublishNotReadyAddresses {
			t.Errorf("%s needs a headless Service of its own name that lists unready pods, got %+v", name, service.Spec)
		}
		if !policySelects(service.Spec.Selector, set.Spec.Template.Labels) || !maps.Equal(set.Spec.Selector.MatchLabels, service.Spec.Selector) {
			t.Errorf("%s: Service %v and StatefulSet %v must select pods labelled %v", name, service.Spec.Selector, set.Spec.Selector.MatchLabels, set.Spec.Template.Labels)
		}
		// What a pod knows about its role and the dataset outlives the pod.
		if claims := set.Spec.VolumeClaimTemplates; len(claims) != 1 || claims[0].Name != "data" {
			t.Errorf("%s needs one data volume per pod, got %+v", name, claims)
		}
	}
}

// Services select pods by label: the SFU's must never match a store pod.
func TestLivekitStorePodsAreNotSFUPods(t *testing.T) {
	objects := renderLivekitObjects(t, livekitStoreOn...)
	for _, service := range []string{"tenant-a", "tenant-a-rtc", "tenant-a-turn", "tenant-a-turn-udp"} {
		selector := livekitObject[corev1.Service](t, objects, "Service/"+service).Spec.Selector
		for _, set := range []string{"tenant-a-store", "tenant-a-store-sentinel"} {
			labels := livekitObject[appsv1.StatefulSet](t, objects, "StatefulSet/"+set).Spec.Template.Labels
			if policySelects(selector, labels) {
				t.Errorf("Service %s sends SFU traffic to %s", service, set)
			}
		}
	}
}

// Nothing is connected to the store yet (#1535). Turning it on must not touch
// the SFU: a new SFU pod ends every call.
func TestLivekitStoreLeavesTheSFUAlone(t *testing.T) {
	off, on := renderLivekitObjects(t), renderLivekitObjects(t, livekitStoreOn...)
	for key := range off {
		if strings.Contains(key, "store") {
			t.Errorf("%s is rendered with the store off", key)
		}
		if !reflect.DeepEqual(off[key], on[key]) {
			t.Errorf("turning the store on changes %s", key)
		}
	}
	var added []string
	for key := range on {
		if _, ok := off[key]; !ok {
			added = append(added, key)
		}
	}
	slices.Sort(added)
	scripts, _ := livekitStoreScripts(t, on)
	want := []string{
		"CiliumNetworkPolicy/tenant-a-store-policy",
		scripts, "ConfigMap/tenant-a-store-connection",
		"Service/tenant-a-store", "Service/tenant-a-store-sentinel",
		"StatefulSet/tenant-a-store", "StatefulSet/tenant-a-store-sentinel",
	}
	if !slices.Equal(added, want) {
		t.Errorf("the store adds %v, want %v", added, want)
	}
}

func TestLivekitStoreResourcesMatchTheirSchemas(t *testing.T) {
	validate := livekitSchemaValidator(t)
	for key, object := range renderLivekitObjects(t, livekitStoreOn...) {
		if err := validate(object); err != nil {
			t.Errorf("%s: %v", key, err)
		}
	}
}

func livekitStorePods(t *testing.T, overrides ...string) map[string]corev1.PodSpec {
	t.Helper()
	objects := renderLivekitObjects(t, append(slices.Clone(livekitStoreOn), overrides...)...)
	pods := map[string]corev1.PodSpec{}
	for _, name := range []string{"tenant-a-store", "tenant-a-store-sentinel"} {
		pods[name] = livekitObject[appsv1.StatefulSet](t, objects, "StatefulSet/"+name).Spec.Template.Spec
	}
	return pods
}

func TestLivekitStorePodsAreHardened(t *testing.T) {
	for name, pod := range livekitStorePods(t) {
		container := pod.Containers[0]
		if !livekitImageDigestRE.MatchString(container.Image) || !strings.HasPrefix(container.Image, "valkey/valkey:") {
			t.Errorf("%s image %q is not Valkey pinned by digest", name, container.Image)
		}
		if s := container.SecurityContext; s == nil || !*s.RunAsNonRoot || !*s.ReadOnlyRootFilesystem || *s.AllowPrivilegeEscalation ||
			!slices.Equal(s.Capabilities.Drop, []corev1.Capability{"ALL"}) || len(s.Capabilities.Add) != 0 {
			t.Errorf("%s container security context is too wide: %+v", name, s)
		}
		if pod.SecurityContext.SeccompProfile.Type != corev1.SeccompProfileTypeRuntimeDefault || *pod.AutomountServiceAccountToken {
			t.Errorf("%s needs the default seccomp profile and no API token", name)
		}
		if !namesCPUAndMemory(container.Resources.Requests) || !namesCPUAndMemory(container.Resources.Limits) {
			t.Errorf("%s needs CPU and memory requests and limits, got %+v", name, container.Resources)
		}
	}
}

func namesCPUAndMemory(list corev1.ResourceList) bool {
	return !list.Cpu().IsZero() && !list.Memory().IsZero()
}

func TestLivekitStoreProbesAreDistinctAndAskTheStore(t *testing.T) {
	script, err := os.ReadFile(livekitChartPath + "/files/store/store.sh")
	if err != nil {
		t.Fatal(err)
	}
	for name, pod := range livekitStorePods(t) {
		container := pod.Containers[0]
		startup, readiness, liveness := container.StartupProbe, container.ReadinessProbe, container.LivenessProbe
		checkLivekitStoreProbe(t, name+" startup", startup, string(script))
		checkLivekitStoreProbe(t, name+" readiness", readiness, string(script))
		checkLivekitStoreProbe(t, name+" liveness", liveness, string(script))
		if reflect.DeepEqual(readiness.Exec, liveness.Exec) || reflect.DeepEqual(startup, liveness) {
			t.Errorf("%s probes must be distinct", name)
		}
		// Loading a full 128 MB, after up to 70 s of asking for the primary.
		if budget := startup.PeriodSeconds * (startup.FailureThreshold - 1); budget < 120 {
			t.Errorf("%s has only %ds to start", name, budget)
		}
		// The SFU cannot leave a frozen primary until this probe ends it, and
		// new joins fail until then. A frozen process ignores SIGTERM, so it
		// also gets the whole grace period.
		if liveness.TerminationGracePeriodSeconds == nil {
			t.Fatalf("%s liveness probe needs its own short grace period", name)
		}
		if frozen := int64(liveness.PeriodSeconds*liveness.FailureThreshold+liveness.TimeoutSeconds) + *liveness.TerminationGracePeriodSeconds; frozen > 30 {
			t.Errorf("%s can stay frozen for %ds", name, frozen)
		}
	}
}

// checkLivekitStoreProbe wants a probe that runs a check store.sh knows, with
// timings of its own.
func checkLivekitStoreProbe(t *testing.T, name string, probe *corev1.Probe, script string) {
	t.Helper()
	if probe == nil || probe.Exec == nil || !slices.Contains(probe.Exec.Command, "probe") {
		t.Fatalf("%s probe must ask the store itself, not only find an open port: %+v", name, probe)
	}
	if check := probe.Exec.Command[len(probe.Exec.Command)-1]; !strings.Contains(script, "\n    "+check+")") {
		t.Errorf("store.sh does not know the check %q of the %s probe", check, name)
	}
	if probe.TimeoutSeconds <= 0 || probe.TimeoutSeconds >= probe.PeriodSeconds || probe.FailureThreshold <= 0 {
		t.Errorf("%s probe needs explicit timings with the timeout below the period, got %+v", name, probe)
	}
}

// A misspelled probe must not pass for a healthy pod.
func TestLivekitStoreScriptRefusesAnUnknownProbe(t *testing.T) {
	probe := exec.Command("sh", livekitChartPath+"/files/store/store.sh", "probe", "store-lives")
	probe.Env = []string{"STORE_PASSWORD=x", "STORE_SENTINEL_PASSWORD=x"}
	out, err := probe.CombinedOutput()
	if err == nil || !strings.Contains(string(out), "store-lives") {
		t.Fatalf("expected a failure naming the probe, got %v: %s", err, out)
	}
}

// Flux drops the final newline of a file that ends a manifest, which a local
// render keeps. The settings that store.sh adds must still get their own lines.
func TestLivekitStoreStartsWithoutTheFinalNewlineOfItsConfiguration(t *testing.T) {
	dir := t.TempDir()
	write := func(name, content string) {
		t.Helper()
		if err := os.WriteFile(dir+"/"+name, []byte(content), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	objects := renderLivekitObjects(t, livekitStoreOn...)
	name, _ := livekitStoreScripts(t, objects)
	files := livekitObject[corev1.ConfigMap](t, objects, name).Data
	static := strings.TrimRight(files["valkey.conf"], "\n")
	write("static.conf", static)
	write("store.sh", strings.NewReplacer("/etc/store/valkey.conf", dir+"/static.conf", "/data/", dir+"/").Replace(files["store.sh"]))
	write("valkey-cli", "#!/bin/sh\nexit 1\n")
	write("valkey-server", "#!/bin/sh\ncat \"$1\"\n")

	serve := exec.Command("sh", dir+"/store.sh", "serve")
	serve.Env = []string{
		"PATH=" + dir + ":" + os.Getenv("PATH"), "POD_NAME=tenant-a-store-0", "POD_NAMESPACE=livekit-test", "STORE=tenant-a-store",
		"STORE_PRIMARY_NAME=tenant-a", "STORE_PASSWORD=x", "STORE_SENTINEL_PASSWORD=y", "STORE_MAX_MEMORY=128mb",
	}
	out, err := serve.CombinedOutput()
	if err != nil {
		t.Fatalf("serve: %v\n%s", err, out)
	}
	lines := strings.Split(string(out), "\n")
	last := static[strings.LastIndex(static, "\n")+1:]
	for _, want := range []string{last, "port 6379", "requirepass x"} {
		if !slices.Contains(lines, want) {
			t.Errorf("the configuration has no line %q:\n%s", want, out)
		}
	}
}

// The passwords reach the pods from the named Secret and appear nowhere else.
func TestLivekitStorePasswordsComeFromTheSecret(t *testing.T) {
	for name, pod := range livekitStorePods(t, "store.auth.passwordKey=data-key", "store.auth.sentinelPasswordKey=sentinel-key") {
		got := map[string]string{}
		for _, env := range pod.Containers[0].Env {
			if env.ValueFrom != nil && env.ValueFrom.SecretKeyRef != nil {
				got[env.Name] = env.ValueFrom.SecretKeyRef.Name + "/" + env.ValueFrom.SecretKeyRef.Key
			}
		}
		want := map[string]string{"STORE_PASSWORD": "tenant-a-store-auth/data-key", "STORE_SENTINEL_PASSWORD": "tenant-a-store-auth/sentinel-key"}
		if !maps.Equal(got, want) {
			t.Errorf("%s reads %v, want %v", name, got, want)
		}
	}
}

// livekitStoreScripts returns the ConfigMap that both StatefulSets mount their
// scripts from, and the two pod templates.
func livekitStoreScripts(t *testing.T, objects map[string]map[string]any) (string, []corev1.PodTemplateSpec) {
	t.Helper()
	var names []string
	var pods []corev1.PodTemplateSpec
	for _, set := range []string{"tenant-a-store", "tenant-a-store-sentinel"} {
		pod := livekitObject[appsv1.StatefulSet](t, objects, "StatefulSet/"+set).Spec.Template
		pods = append(pods, pod)
		for _, volume := range pod.Spec.Volumes {
			if volume.ConfigMap != nil {
				names = append(names, "ConfigMap/"+volume.ConfigMap.Name)
			}
		}
	}
	if len(names) != 2 || names[0] != names[1] {
		t.Fatalf("the store's pods must mount one and the same ConfigMap, got %v", names)
	}
	if data := livekitObject[corev1.ConfigMap](t, objects, names[0]).Data; data["store.sh"] == "" || data["valkey.conf"] == "" {
		t.Fatalf("%s lacks the store's files", names[0])
	}
	return names[0], pods
}

// Running pods see a change of a ConfigMap they mount, while their probe
// commands stay the old ones. So changed files need a ConfigMap of their own,
// which only the replaced pods mount. And a chart bump that does not change the
// files must not restart the store.
func TestLivekitStorePodsKeepTheScriptsTheyStartedWith(t *testing.T) {
	name, pods := livekitStoreScripts(t, renderLivekitObjects(t, livekitStoreOn...))
	for _, test := range []struct {
		file, old, new string
		replaces       bool
	}{
		{"Chart.yaml", "\nversion: ", "\nversion: 1", false},
		{"files/store/store.sh", "store-live)", "store-alive)", true},
		{"files/store/valkey.conf", "appendfsync everysec", "appendfsync always", true},
	} {
		t.Run(test.file, func(t *testing.T) {
			chart := t.TempDir()
			if err := os.CopyFS(chart, os.DirFS(livekitChartPath)); err != nil {
				t.Fatal(err)
			}
			content, err := os.ReadFile(chart + "/" + test.file)
			if err != nil {
				t.Fatal(err)
			}
			changed := strings.Replace(string(content), test.old, test.new, 1)
			if changed == string(content) {
				t.Fatalf("no %q to change", test.old)
			}
			if err := os.WriteFile(chart+"/"+test.file, []byte(changed), 0o644); err != nil {
				t.Fatal(err)
			}
			newName, newPods := livekitStoreScripts(t, renderLivekitObjectsOf(t, chart, livekitStoreOn...))
			if (newName != name) != test.replaces {
				t.Errorf("the pods mounted %s, now %s", name, newName)
			}
			for i := range pods {
				if reflect.DeepEqual(newPods[i], pods[i]) == test.replaces {
					t.Errorf("pod template %d changed: %v, want %v", i, !test.replaces, test.replaces)
				}
			}
		})
	}
}

func TestLivekitStoreConnectionDetails(t *testing.T) {
	data := livekitObject[corev1.ConfigMap](t, renderLivekitObjects(t, livekitStoreOn...), "ConfigMap/tenant-a-store-connection").Data
	want := map[string]string{
		"redis.yaml": `sentinel_master_name: "tenant-a"
sentinel_addresses:
  - "tenant-a-store-sentinel-0.tenant-a-store-sentinel.livekit-test.svc:26379"
  - "tenant-a-store-sentinel-1.tenant-a-store-sentinel.livekit-test.svc:26379"
  - "tenant-a-store-sentinel-2.tenant-a-store-sentinel.livekit-test.svc:26379"
`,
		"secretName":          "tenant-a-store-auth",
		"passwordKey":         "password",
		"sentinelPasswordKey": "sentinel-password",
	}
	if !maps.Equal(data, want) {
		t.Errorf("connection details\n%v\nwant\n%v", data, want)
	}
}

// livekitPodLabels are a pod's labels as Cilium sees them.
func livekitPodLabels(name, instance, component string) map[string]string {
	labels := map[string]string{"app.kubernetes.io/name": name, "app.kubernetes.io/instance": instance, "io.kubernetes.pod.namespace": "livekit-test"}
	if component != "" {
		labels["app.kubernetes.io/component"] = component
	}
	return labels
}

// Who may open which port of the store. The recorder's labels are those that
// the chart's component rules give it (#1564).
func TestLivekitStorePolicyAdmitsOnlyThisRelease(t *testing.T) {
	objects := renderLivekitObjects(t, livekitStoreOn...)
	policy := livekitObject[livekitStorePolicy](t, objects, "CiliumNetworkPolicy/tenant-a-store-policy")
	for _, component := range []string{"store", "store-sentinel"} {
		if !policy.Spec.EndpointSelector.matches(livekitPodLabels("livekit-sfu-store", "tenant-a", component)) {
			t.Errorf("the policy does not cover %s", component)
		}
	}
	all, none := []string{"26379/TCP", "6379/TCP"}, []string{}
	for name, test := range map[string]struct {
		labels map[string]string
		want   []string
	}{
		"the SFU":                    {livekitObject[appsv1.Deployment](t, objects, "Deployment/tenant-a").Spec.Template.Labels, all},
		"the recorder":               {livekitPodLabels("livekit-sfu-recorder", "tenant-a", "recorder"), all},
		"a data pod":                 {livekitPodLabels("livekit-sfu-store", "tenant-a", "store"), all},
		"a sentinel":                 {livekitPodLabels("livekit-sfu-store", "tenant-a", "store-sentinel"), all},
		"another release's SFU":      {livekitPodLabels("livekit-sfu", "tenant-b", ""), none},
		"another release's recorder": {livekitPodLabels("livekit-sfu-recorder", "tenant-b", "recorder"), none},
		"another release's store":    {livekitPodLabels("livekit-sfu-store", "tenant-b", "store"), none},
		"this release's coturn":      {livekitPodLabels("livekit-sfu-coturn", "tenant-a", "coturn"), none},
		"an unrelated pod":           {map[string]string{"app": "web", "io.kubernetes.pod.namespace": "livekit-test"}, none},
	} {
		if got := policy.admits(t, test.labels); !slices.Equal(got, test.want) {
			t.Errorf("%s may open %v, want %v", name, got, test.want)
		}
	}
	// The store's pods reach each other and DNS, and nothing else.
	if got, want := policy.reaches(t), []string{"dns:53", "store:26379", "store:6379"}; !slices.Equal(got, want) {
		t.Errorf("the store may reach %v, want %v", got, want)
	}
}

// admits lists the ports that a pod with these labels may open.
func (policy livekitStorePolicy) admits(t *testing.T, labels map[string]string) []string {
	t.Helper()
	ports := []string{}
	for _, rule := range policy.Spec.Ingress {
		if len(rule.FromEndpoints) == 0 {
			t.Fatal("an ingress rule without fromEndpoints admits everyone")
		}
		if !slices.ContainsFunc(rule.FromEndpoints, func(from livekitStoreSelector) bool { return from.matches(labels) }) {
			continue
		}
		for _, port := range rule.ToPorts[0].Ports {
			ports = append(ports, port.Port+"/"+port.Protocol)
		}
	}
	slices.Sort(ports)
	return slices.Compact(ports)
}

// reaches lists what the store's pods may open, as target:port.
func (policy livekitStorePolicy) reaches(t *testing.T) []string {
	t.Helper()
	var egress []string
	for _, rule := range policy.Spec.Egress {
		if len(rule.ToEndpoints) == 0 {
			t.Fatal("an egress rule without toEndpoints reaches everything")
		}
		for _, to := range rule.ToEndpoints {
			for _, port := range rule.ToPorts[0].Ports {
				egress = append(egress, livekitEgressTarget(to)+":"+port.Port)
			}
		}
	}
	slices.Sort(egress)
	return egress
}

func livekitEgressTarget(to livekitStoreSelector) string {
	ownStore := to.matches(livekitPodLabels("livekit-sfu-store", "tenant-a", "store")) &&
		to.matches(livekitPodLabels("livekit-sfu-store", "tenant-a", "store-sentinel"))
	switch {
	case ownStore && !to.matches(livekitPodLabels("livekit-sfu-store", "tenant-b", "store")):
		return "store"
	case to.MatchLabels["k8s:k8s-app"] == "kube-dns":
		return "dns"
	default:
		return "other"
	}
}

// livekitStorePolicy is the part of a CiliumNetworkPolicy the store uses.
// Any other field fails the strict decoding: a rule this test does not know
// could admit more than it sees.
type livekitStorePolicy struct {
	APIVersion string         `json:"apiVersion"`
	Kind       string         `json:"kind"`
	Metadata   map[string]any `json:"metadata"`
	Spec       struct {
		EndpointSelector livekitStoreSelector `json:"endpointSelector"`
		Ingress          []struct {
			FromEndpoints []livekitStoreSelector `json:"fromEndpoints"`
			ToPorts       []livekitStorePorts    `json:"toPorts"`
		} `json:"ingress"`
		Egress []struct {
			ToEndpoints []livekitStoreSelector `json:"toEndpoints"`
			ToPorts     []livekitStorePorts    `json:"toPorts"`
		} `json:"egress"`
	} `json:"spec"`
}

type livekitStorePorts struct {
	Ports []struct {
		Port     string `json:"port"`
		Protocol string `json:"protocol"`
	} `json:"ports"`
}

type livekitStoreSelector struct {
	MatchLabels map[string]string `json:"matchLabels"`
}

// An endpoint selector without a namespace means the policy's own.
func (s livekitStoreSelector) matches(labels map[string]string) bool {
	if len(s.MatchLabels) == 0 {
		return true
	}
	for key, value := range s.MatchLabels {
		if actual, ok := labels[strings.TrimPrefix(key, "k8s:")]; !ok || actual != value {
			return false
		}
	}
	return true
}

func TestLivekitStoreRejectsUnusableValues(t *testing.T) {
	for _, test := range []struct{ override, want string }{
		{"store.auth.existingSecret=", "store.auth.existingSecret is required"},
		{"store.auth.passwordKey=", "store.auth.passwordKey"},
		{"store.auth.sentinelPasswordKey=", "store.auth.sentinelPasswordKey"},
		{"store.image.tag=9.2.2", "store.image.tag must be a version tag pinned by digest"},
		{"store.image.tag=latest@sha256:" + strings.Repeat("a", 64), "store.image.tag must be a version tag pinned by digest"},
		{"store.probes.readiness.terminationGracePeriodSeconds=5", "store.probes.readiness.terminationGracePeriodSeconds"},
		{"store.probes.liveness=null", "store.probes.liveness"},
		{"store.probes.startup.tcpSocket.port=6379", "store.probes.startup.tcpSocket"},
		{"store.maxMemory=128Mi", "store.maxMemory"},
		{"store.maxMemory=134217728", "store.maxMemory"},
		{"store.sentinel.downAfterMilliseconds=null", "store.sentinel.downAfterMilliseconds"},
		{"store.sentinel.failoverTimeoutMilliseconds=0", "store.sentinel.failoverTimeoutMilliseconds"},
	} {
		t.Run(test.override, func(t *testing.T) {
			args := []string{"-f", "testdata/livekit-sfu/tenant-a.yaml"}
			for _, override := range append(slices.Clone(livekitStoreOn), test.override) {
				args = append(args, "--set", override)
			}
			out, err := renderLivekitRelease(t, "tenant-a", args...)
			if err == nil || !strings.Contains(out, test.want) {
				t.Fatalf("expected a failure naming %q, got %v:\n%s", test.want, err, out)
			}
		})
	}
}

// A StatefulSet names its pods and revisions after itself, in labels of at
// most 63 characters: "<release>-store-sentinel-<10-character hash>".
func TestLivekitStoreLimitsTheReleaseName(t *testing.T) {
	args := []string{"-f", "testdata/livekit-sfu/tenant-a.yaml", "--set", livekitStoreOn[0], "--set", livekitStoreOn[1]}
	if out, err := renderLivekitRelease(t, strings.Repeat("a", 37), args...); err != nil {
		t.Fatalf("37 characters must fit: %v\n%s", err, out)
	}
	if out, err := renderLivekitRelease(t, strings.Repeat("a", 38), args...); err == nil || !strings.Contains(out, "37 characters") {
		t.Fatalf("expected a release name of 38 characters to fail, got %v:\n%s", err, out)
	}
}

// Two releases in one namespace: no shared name, and neither store admits or
// selects anything of the other.
func TestLivekitStoresOfTwoReleasesDoNotClash(t *testing.T) {
	a := renderLivekitFixture(t, "tenant-a", "tenant-a", "store.enabled=true", "store.auth.existingSecret=tenant-a-store-auth")
	b := renderLivekitFixture(t, "tenant-b", "tenant-b", "store.enabled=true", "store.auth.existingSecret=tenant-b-store-auth")
	if len(a.storePods) != 2 || len(a.storeAdmits) == 0 || a.storePrimary != "tenant-a" {
		t.Fatalf("incomplete store inventory: %+v", a)
	}
	if err := checkLivekitReleaseClashes(a, b); err != nil {
		t.Fatal(err)
	}
	shared := renderLivekitFixture(t, "tenant-b", "tenant-b", "store.enabled=true", "store.auth.existingSecret=tenant-a-store-auth")
	if err := checkLivekitReleaseClashes(a, shared); err == nil || !strings.Contains(err.Error(), "store Secret clash: tenant-a-store-auth") {
		t.Fatalf("wanted a store Secret clash, got %v", err)
	}
}

func TestLivekitChartListsTheStoreVersion(t *testing.T) {
	chart := readYAML[struct {
		Annotations map[string]string `yaml:"annotations"`
	}](t, livekitChartPath+"/Chart.yaml")
	values := readYAML[struct {
		Store struct {
			Image struct {
				Tag string `yaml:"tag"`
			} `yaml:"image"`
		} `yaml:"store"`
	}](t, livekitChartPath+"/values.yaml")
	version, _, _ := strings.Cut(values.Store.Image.Tag, "@")
	if listed := chart.Annotations["waddle.social/component-versions"]; !strings.Contains(listed, "store: "+version+"\n") {
		t.Errorf("the chart carries store %s but lists:\n%s", version, listed)
	}
}

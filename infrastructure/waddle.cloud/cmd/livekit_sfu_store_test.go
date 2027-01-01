package cmd

import (
	"bufio"
	"os"
	"os/exec"
	"reflect"
	"slices"
	"strings"
	"syscall"
	"testing"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/yaml"
)

func livekitSFUContainer(t *testing.T, objects map[string]map[string]any, release string) corev1.Container {
	t.Helper()
	return livekitObject[appsv1.Deployment](t, objects, "Deployment/"+release).Spec.Template.Spec.Containers[0]
}

// The SFU uses the store that its release runs, and nothing else changes: not
// the Services, and not the SFU of a release without a store.
func TestLivekitStoreChangesOnlyTheSFUPodAndItsPolicy(t *testing.T) {
	off, on := renderLivekitObjects(t), renderLivekitObjects(t, livekitStoreOn...)
	var changed, added []string
	for key := range on {
		if _, ok := off[key]; !ok {
			added = append(added, key)
		} else if !reflect.DeepEqual(off[key], on[key]) {
			changed = append(changed, key)
		}
	}
	slices.Sort(added)
	slices.Sort(changed)
	if want := []string{"CiliumNetworkPolicy/tenant-a-policy", "ConfigMap/tenant-a", "Deployment/tenant-a"}; !slices.Equal(changed, want) {
		t.Errorf("the store changes %v, want %v", changed, want)
	}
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
	if sfu := livekitSFUContainer(t, off, "tenant-a"); sfu.Command != nil || strings.Contains(livekitObject[corev1.ConfigMap](t, off, "ConfigMap/tenant-a").Data["config.yaml"], "redis") {
		t.Errorf("an SFU without a store is set up for one: %v", sfu.Command)
	}
}

// The configuration holds no password: it is in a ConfigMap.
func TestLivekitSFUIsConnectedToItsStore(t *testing.T) {
	objects := renderLivekitObjects(t, livekitStoreOn...)
	var config struct {
		Redis map[string]any `json:"redis"`
	}
	var connection map[string]any
	for name, into := range map[string]any{"tenant-a": &config, "tenant-a-store-connection": &connection} {
		data := livekitObject[corev1.ConfigMap](t, objects, "ConfigMap/"+name).Data
		if err := yaml.Unmarshal([]byte(data["config.yaml"]+data["redis.yaml"]), into); err != nil {
			t.Fatal(err)
		}
	}
	if len(connection) != 2 || !reflect.DeepEqual(config.Redis, connection) {
		t.Errorf("the SFU uses %v, the store's connection is %v", config.Redis, connection)
	}
	got := map[string]string{}
	for _, env := range livekitSFUContainer(t, objects, "tenant-a").Env {
		if env.ValueFrom != nil && env.ValueFrom.SecretKeyRef != nil {
			got[env.Name] = env.ValueFrom.SecretKeyRef.Name + "/" + env.ValueFrom.SecretKeyRef.Key
		}
	}
	want := map[string]string{
		"LIVEKIT_REDIS_PASSWORD":          "tenant-a-store-auth/password",
		"LIVEKIT_REDIS_SENTINEL_PASSWORD": "tenant-a-store-auth/sentinel-password",
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("the SFU reads %v, want %v", got, want)
	}
}

// A pod that waits for the store runs the script as its first process, which
// ignores SIGTERM unless it handles it. It would wait on for hours after it was
// deleted, and then start as a second SFU.
func TestLivekitSFUStopsWhileItWaitsForItsStore(t *testing.T) {
	sfu := livekitSFUContainer(t, renderLivekitObjects(t, livekitStoreOn...), "tenant-a")
	start := exec.Command("sh", "-c", sfu.Command[2])
	// Without hosts to ask, it waits.
	start.Env = []string{"PATH=" + os.Getenv("PATH"), "STORE_HOSTS=", "LIVEKIT_REDIS_PASSWORD=x"}
	out, err := start.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := start.Start(); err != nil {
		t.Fatal(err)
	}
	if line, err := bufio.NewReader(out).ReadString('\n'); err != nil || !strings.Contains(line, "waiting") {
		t.Fatalf("expected it to wait, got %q, %v", line, err)
	}
	if err := start.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	_ = start.Wait()
	if code := start.ProcessState.ExitCode(); code != 143 {
		t.Errorf("SIGTERM ended it with code %d, want its own exit with 143", code)
	}
}

// Every signal message passes through the store. LiveKit closes the connection
// of a participant after 7.5 s without an answer, and a failover takes as long.
func TestLivekitSFUWithAStoreKeepsItsParticipantsConnected(t *testing.T) {
	for _, test := range []struct {
		name, want string
		overrides  []string
	}{
		{"without a store", "", nil},
		{"with a store", "90s", livekitStoreOn},
		{"its own value", "20s", append([]string{"livekit.signal_relay.retry_timeout=20s"}, livekitStoreOn...)},
	} {
		t.Run(test.name, func(t *testing.T) {
			var config struct {
				SignalRelay struct {
					RetryTimeout string `json:"retry_timeout"`
				} `json:"signal_relay"`
			}
			data := livekitObject[corev1.ConfigMap](t, renderLivekitObjects(t, test.overrides...), "ConfigMap/tenant-a").Data
			if err := yaml.Unmarshal([]byte(data["config.yaml"]), &config); err != nil {
				t.Fatal(err)
			}
			if got := config.SignalRelay.RetryTimeout; got != test.want {
				t.Errorf("retry_timeout is %q, want %q", got, test.want)
			}
		})
	}
}

// `/` fails while the store is away. Readiness would then take the media ports
// out of their Service, and liveness would end every call.
func TestLivekitSFUWithAStoreStaysUpWithoutIt(t *testing.T) {
	sfu := livekitSFUContainer(t, renderLivekitObjects(t, livekitStoreOn...), "tenant-a")
	for name, probe := range map[string]struct {
		*corev1.Probe
		path, port string
	}{
		"startup":   {sfu.StartupProbe, "/", "http"},
		"readiness": {sfu.ReadinessProbe, "/metrics", "prometheus"},
		"liveness":  {sfu.LivenessProbe, "/metrics", "prometheus"},
	} {
		if get := probe.HTTPGet; get == nil || get.Path != probe.path || get.Port.String() != probe.port {
			t.Errorf("%s probe asks %+v, want %s on %s", name, get, probe.path, probe.port)
		}
	}
}

func TestLivekitStoreRejectsSettingsTheSFUCannotUse(t *testing.T) {
	for override, want := range map[string]string{
		"livekit.prometheus.port=0":            "livekit.prometheus.port",
		"livekit.prometheus.username=scraper":  "livekit.prometheus.username",
		"livekit.redis.address=elsewhere:6379": "livekit.redis",
	} {
		args := []string{"-f", "testdata/livekit-sfu/tenant-a.yaml", "--set", override}
		for _, value := range livekitStoreOn {
			args = append(args, "--set", value)
		}
		if out, err := renderLivekitRelease(t, "tenant-a", args...); err == nil || !strings.Contains(out, want) {
			t.Errorf("%s: expected a failure naming %s, got %v\n%s", override, want, err, out)
		}
	}
}

// An SFU that is killed leaves its rooms in the store. The next one must not
// start before they are gone, and only the primary can remove them.
func TestLivekitSFUForgetsOldRoomsBeforeItStarts(t *testing.T) {
	sfu := livekitSFUContainer(t, renderLivekitObjects(t, livekitStoreOn...), "tenant-a")
	if len(sfu.Command) != 3 || sfu.Command[0] != "/bin/sh" || sfu.Command[1] != "-c" {
		t.Fatalf("unexpected command %v", sfu.Command)
	}
	dir := t.TempDir()
	// The first round finds no primary. In the second one, store-1 is it.
	fakes := map[string]string{
		"nc": `#!/bin/sh
host=$3
cat > "$DIR/sent"
echo "$host" >> "$DIR/asked"
case "$host $(grep -c . "$DIR/asked")" in
  *store-1*' 4') printf '+OK\r\n$9\r\nforgotten\r\n+OK\r\n' ;;
  *store-1*) exit 1 ;;
  *) printf '+OK\r\n-READONLY You can not write against a read only replica.\r\n+OK\r\n' ;;
esac
`,
		"sleep":          "#!/bin/sh\n",
		"livekit-server": "#!/bin/sh\necho started >> \"$DIR/asked\"\n",
	}
	for name, content := range fakes {
		if err := os.WriteFile(dir+"/"+name, []byte(content), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	start := exec.Command("sh", "-c", strings.ReplaceAll(sfu.Command[2], "/livekit-server", dir+"/livekit-server"))
	start.Env = []string{"PATH=" + dir + ":" + os.Getenv("PATH"), "DIR=" + dir, "LIVEKIT_REDIS_PASSWORD=pass.word"}
	for _, env := range sfu.Env {
		if env.Value != "" {
			start.Env = append(start.Env, env.Name+"="+env.Value)
		}
	}
	if out, err := start.CombinedOutput(); err != nil || strings.Contains(string(out), "pass.word") {
		t.Fatalf("start: %v\n%s", err, out)
	}
	read := func(name string) string {
		content, err := os.ReadFile(dir + "/" + name)
		if err != nil {
			t.Fatal(err)
		}
		return string(content)
	}
	first, second := "tenant-a-store-0.tenant-a-store.livekit-test.svc\n", "tenant-a-store-1.tenant-a-store.livekit-test.svc\n"
	if got, want := read("asked"), first+second+first+second+"started\n"; got != want {
		t.Errorf("asked\n%swant\n%s", got, want)
	}
	sent := read("sent")
	if !strings.HasPrefix(sent, "AUTH pass.word\r\n") {
		t.Errorf("no login in %q", sent)
	}
	// Everything that LiveKit's RedisStore.DeleteRoom and its router keep for a room.
	for _, forgotten := range []string{"nodes", "rooms", "room_internal", "room_node_map", "room_lock:*", "room_participants:*", "agent_dispatch:*", "agent_job:*"} {
		if !strings.Contains(sent, "'"+forgotten+"'") {
			t.Errorf("%s stays in the store, sent %q", forgotten, sent)
		}
	}
	for _, kept := range []string{"egress", "token_revocation", "FLUSH"} {
		if strings.Contains(sent, kept) {
			t.Errorf("recordings and revoked tokens must stay, sent %q", sent)
		}
	}
}

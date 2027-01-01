package cmd

import (
	"reflect"
	"regexp"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"
)

// livekitWorstCaseStartupSeconds bounds how long livekit-server v1.13.11 can
// take, with use_external_ip, from process start to a 200 on its health check:
//   - config validation resolves the external IP over STUN before any listener
//     opens: 3 attempts, each bounded at 3 default STUN servers x (5s ping +
//     5s validation) = 30s, plus a 0.5s pause after each failure: 91.5s;
//   - NewWebRTCConfig maps local IPs to external ones, capped by a 5s timer
//     that is reset to 1s on the first answer: 6s;
//   - the first node-stats update that makes `/` answer 200 runs 2s after the
//     router starts.
//
// That is 99.5s. Kubelet must not restart the container inside it.
const livekitWorstCaseStartupSeconds = 100

var livekitImageDigestRE = regexp.MustCompile(`^[a-z0-9./_-]+:v?[0-9][a-zA-Z0-9._-]*@sha256:[a-f0-9]{64}$`)

type livekitProbe struct {
	HTTPGet *struct {
		Path string `yaml:"path"`
		Port string `yaml:"port"`
	} `yaml:"httpGet"`
	InitialDelaySeconds           int  `yaml:"initialDelaySeconds"`
	PeriodSeconds                 int  `yaml:"periodSeconds"`
	TimeoutSeconds                int  `yaml:"timeoutSeconds"`
	FailureThreshold              int  `yaml:"failureThreshold"`
	SuccessThreshold              int  `yaml:"successThreshold"`
	TerminationGracePeriodSeconds *int `yaml:"terminationGracePeriodSeconds"`
}

type livekitContainer struct {
	Name           string        `yaml:"name"`
	Image          string        `yaml:"image"`
	StartupProbe   *livekitProbe `yaml:"startupProbe"`
	ReadinessProbe *livekitProbe `yaml:"readinessProbe"`
	LivenessProbe  *livekitProbe `yaml:"livenessProbe"`
}

func renderLivekitContainer(t *testing.T, args ...string) livekitContainer {
	t.Helper()
	out, err := renderLivekitRelease(t, "livekit-sfu", append(append([]string{}, args...), "--show-only", "templates/deployment.yaml")...)
	if err != nil {
		t.Fatalf("render deployment: %v\n%s", err, out)
	}
	var dep struct {
		Spec struct {
			Template struct {
				Spec struct {
					TerminationGracePeriodSeconds int                `yaml:"terminationGracePeriodSeconds"`
					Containers                    []livekitContainer `yaml:"containers"`
				} `yaml:"spec"`
			} `yaml:"template"`
		} `yaml:"spec"`
	}
	if err := yaml.Unmarshal([]byte(out), &dep); err != nil {
		t.Fatal(err)
	}
	for _, c := range dep.Spec.Template.Spec.Containers {
		if c.Name == "livekit" {
			return c
		}
	}
	t.Fatalf("no livekit container in\n%s", out)
	return livekitContainer{}
}

// minFailingSpan is the shortest time between the first failed probe and
// the one that reaches failureThreshold, when kubelet acts. A refused
// connection fails at once, so the timeout adds nothing to the minimum.
func (p livekitProbe) minFailingSpan() int {
	return p.PeriodSeconds * (p.FailureThreshold - 1)
}

// maxFailingSpan is the longest time from the process going silent to
// kubelet acting: up to one period before the first failed probe starts.
func (p livekitProbe) maxFailingSpan() int {
	return p.PeriodSeconds*p.FailureThreshold + p.TimeoutSeconds
}

// The address of an SFU with a store is in cmd/livekit_sfu_store_test.go.
func assertLivekitProbes(t *testing.T, c livekitContainer, store bool) {
	t.Helper()
	probes := map[string]*livekitProbe{"startup": c.StartupProbe, "readiness": c.ReadinessProbe, "liveness": c.LivenessProbe}
	for name, p := range probes {
		if p == nil {
			t.Fatalf("%s probe missing", name)
		}
		// `/` is livekit-server's health check: 200 while its node-stats
		// loop has run within 4s, 406 otherwise.
		if !store && (p.HTTPGet == nil || p.HTTPGet.Path != "/" || p.HTTPGet.Port != "http") {
			t.Errorf("%s probe must GET / on the http port, got %+v", name, p.HTTPGet)
		}
		if p.PeriodSeconds <= 0 || p.TimeoutSeconds <= 0 || p.FailureThreshold <= 0 || p.TimeoutSeconds >= p.PeriodSeconds {
			t.Errorf("%s probe needs explicit timings with timeout below period, got %+v", name, *p)
		}
	}
	if reflect.DeepEqual(c.StartupProbe, c.ReadinessProbe) || reflect.DeepEqual(c.StartupProbe, c.LivenessProbe) || reflect.DeepEqual(c.ReadinessProbe, c.LivenessProbe) {
		t.Errorf("startup, readiness and liveness probes must be distinct: %+v %+v %+v", *c.StartupProbe, *c.ReadinessProbe, *c.LivenessProbe)
	}
	if got := c.StartupProbe.InitialDelaySeconds + c.StartupProbe.minFailingSpan(); got < livekitWorstCaseStartupSeconds {
		t.Errorf("startup budget %ds is below the %ds external-address discovery can take", got, livekitWorstCaseStartupSeconds)
	}
	// A restart drops every call on the single SFU pod: only a process that
	// has stopped answering for a minute is restarted.
	if got := c.LivenessProbe.minFailingSpan(); got < 60 {
		t.Errorf("liveness can restart after %ds of failures, want at least 60s", got)
	}
	if got := c.ReadinessProbe.maxFailingSpan(); got > 15 {
		t.Errorf("readiness can take %ds to remove a silent pod, want at most 15s", got)
	}
	// livekit-server answers SIGTERM by waiting for every participant to
	// leave, for up to the pod's 18000s grace. A probe kill must not.
	for name, p := range map[string]*livekitProbe{"startup": c.StartupProbe, "liveness": c.LivenessProbe} {
		if p.TerminationGracePeriodSeconds == nil || *p.TerminationGracePeriodSeconds <= 0 || *p.TerminationGracePeriodSeconds > 120 {
			t.Errorf("%s probe must bound its kill with a short terminationGracePeriodSeconds, got %v", name, p.TerminationGracePeriodSeconds)
		}
	}
}

func TestLivekitProbesAreDistinctAndTuned(t *testing.T) {
	assertLivekitProbes(t, renderLivekitContainer(t, livekitBaselineArgs...), false)
}

// A probes override in the production release must keep the same guarantees.
func TestLivekitProductionProbesAreTuned(t *testing.T) {
	assertLivekitProbes(t, renderLivekitContainer(t, livekitProductionArgs(t)...), true)
}

func TestLivekitProbeTimingsAreConfigurable(t *testing.T) {
	args := append(append([]string{}, livekitBaselineArgs...),
		"--set", "probes.startup.failureThreshold=48",
		"--set", "probes.readiness.periodSeconds=4",
		"--set", "probes.liveness.timeoutSeconds=7",
	)
	c := renderLivekitContainer(t, args...)
	if c.StartupProbe == nil || c.ReadinessProbe == nil || c.LivenessProbe == nil {
		t.Fatalf("probes missing: %+v", c)
	}
	if c.StartupProbe.FailureThreshold != 48 || c.ReadinessProbe.PeriodSeconds != 4 || c.LivenessProbe.TimeoutSeconds != 7 {
		t.Fatalf("probe overrides not rendered: %+v %+v %+v", *c.StartupProbe, *c.ReadinessProbe, *c.LivenessProbe)
	}
}

func TestLivekitRejectsInvalidProbeOverrides(t *testing.T) {
	for _, override := range [][]string{
		{"--set", "probes.readiness.terminationGracePeriodSeconds=20"},
		{"--set-json", `probes={"startup":null}`},
		{"--set-json", `probes={"readiness":null,"liveness":null,"startup":null}`},
		{"--set-json", `probes.startup={"exec":{"command":["true"]}}`},
	} {
		args := append(append([]string{}, livekitBaselineArgs...), override...)
		out, err := renderLivekitRelease(t, "livekit-sfu", args...)
		if err == nil || !regexp.MustCompile(`execution error at .*validations\.yaml.*: probes\.`).MatchString(out) {
			t.Errorf("%v rendered without a probe error: %v\n%s", override, err, out)
		}
	}
}

func TestLivekitImageIsPinnedByDigest(t *testing.T) {
	c := renderLivekitContainer(t, livekitBaselineArgs...)
	if !livekitImageDigestRE.MatchString(c.Image) {
		t.Fatalf("default image %q is not pinned as repository:tag@sha256:digest", c.Image)
	}
	for _, tag := range []string{"v1.13.11", "v1.13.11@sha256:abc", "latest@sha256:" + strings.Repeat("a", 64)} {
		args := append(append([]string{}, livekitBaselineArgs...), "--set", "image.tag="+tag)
		out, err := renderLivekitRelease(t, "livekit-sfu", args...)
		if err == nil || !strings.Contains(out, "image.tag must be a version tag pinned by digest") {
			t.Errorf("image.tag=%s rendered without a digest error: %v\n%s", tag, err, out)
		}
	}
}

func TestLivekitProductionImageIsPinnedByDigest(t *testing.T) {
	hr := readYAML[struct {
		Spec struct {
			Values struct {
				Image struct {
					Repository string `yaml:"repository"`
					Tag        string `yaml:"tag"`
				} `yaml:"image"`
			} `yaml:"values"`
		} `yaml:"spec"`
	}](t, gitOpsPath("livekit-sfu", "helmrelease.yaml"))
	image := hr.Spec.Values.Image.Repository + ":" + hr.Spec.Values.Image.Tag
	if !livekitImageDigestRE.MatchString(image) {
		t.Fatalf("production image %q is not pinned as repository:tag@sha256:digest", image)
	}
}

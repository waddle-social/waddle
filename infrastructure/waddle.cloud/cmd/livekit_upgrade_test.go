package cmd

import (
	"regexp"
	"strings"
	"testing"

	"gopkg.in/yaml.v3"
	"k8s.io/apimachinery/pkg/util/version"
)

func TestLivekitPrometheusConfigAndPortsAgree(t *testing.T) {
	const port = 6790
	const override = "livekit.prometheus.port=6790"
	config := renderLivekitConfigYAML(t, override)
	if _, ok := config["prometheus_port"]; ok {
		t.Fatal("rendered config still uses deprecated prometheus_port")
	}
	prometheus, ok := config["prometheus"].(map[string]any)
	if !ok || prometheus["port"] != port {
		t.Fatalf("prometheus config = %v, want port %d", config["prometheus"], port)
	}

	out, err := renderLivekitTemplate(t, "templates/service.yaml", override)
	if err != nil {
		t.Fatalf("render service: %v\n%s", err, out)
	}
	var svc k8sService
	if err := yaml.Unmarshal([]byte(out), &svc); err != nil {
		t.Fatal(err)
	}
	var servicePortFound bool
	for _, p := range svc.Spec.Ports {
		if p.Name == "prometheus" && p.Port == port && p.TargetPort == "prometheus" && p.Protocol == "TCP" {
			servicePortFound = true
		}
	}
	if !servicePortFound {
		t.Fatalf("service does not expose prometheus on %d: %s", port, out)
	}

	out, err = renderLivekitTemplate(t, "templates/deployment.yaml", override)
	if err != nil {
		t.Fatalf("render deployment: %v\n%s", err, out)
	}
	if strings.Contains(out, "--disable-strict-config") {
		t.Fatal("LiveKit must start with strict configuration")
	}
	var dep k8sDeployment
	if err := yaml.Unmarshal([]byte(out), &dep); err != nil {
		t.Fatal(err)
	}
	for _, c := range dep.Spec.Template.Spec.Containers {
		for _, p := range c.Ports {
			if p.Name == "prometheus" && p.ContainerPort == port && p.Protocol == "TCP" {
				return
			}
		}
	}
	t.Fatalf("deployment does not expose prometheus on %d: %s", port, out)
}

func TestLivekitProductionChartAndImageVersionsAgree(t *testing.T) {
	chart := readYAML[struct {
		Version    string `yaml:"version"`
		AppVersion string `yaml:"appVersion"`
	}](t, livekitChartPath+"/Chart.yaml")
	values := readYAML[struct {
		Image struct {
			Tag string `yaml:"tag"`
		} `yaml:"image"`
	}](t, livekitChartPath+"/values.yaml")
	hr := readYAML[struct {
		Spec struct {
			Chart struct {
				Spec struct {
					Version string `yaml:"version"`
				} `yaml:"spec"`
			} `yaml:"chart"`
			Values struct {
				Image struct {
					Tag string `yaml:"tag"`
				} `yaml:"image"`
			} `yaml:"values"`
		} `yaml:"spec"`
	}](t, gitOpsPath("livekit-sfu", "helmrelease.yaml"))
	// Production pins one exact version, so publishing a chart never rolls the
	// shared SFU. Renovate moves the chart ahead of the pin.
	local, err := version.ParseSemantic(chart.Version)
	if err != nil {
		t.Fatal(err)
	}
	pin, err := version.ParseSemantic(hr.Spec.Chart.Spec.Version)
	if err != nil {
		t.Fatalf("production chart version %q must be one exact version: %v", hr.Spec.Chart.Spec.Version, err)
	}
	if pin.LessThan(version.MustParseSemantic("0.7.0")) || local.LessThan(pin) {
		t.Fatalf("production chart version = %s, local chart version = %s; want at least 0.7.0 and not ahead of the local chart", pin, local)
	}
	// The deployment and defaults must agree on the whole pin, digest
	// included. Chart metadata names the release without the digest.
	tag, digest, pinned := strings.Cut(values.Image.Tag, "@")
	if !pinned || !regexp.MustCompile(`^sha256:[a-f0-9]{64}$`).MatchString(digest) {
		t.Fatalf("LiveKit image %q must be pinned by a sha256 digest", values.Image.Tag)
	}
	if chart.AppVersion != tag || values.Image.Tag != hr.Spec.Values.Image.Tag {
		t.Fatalf("chart appVersion %q, default image %q, production image %q must agree", chart.AppVersion, values.Image.Tag, hr.Spec.Values.Image.Tag)
	}
}

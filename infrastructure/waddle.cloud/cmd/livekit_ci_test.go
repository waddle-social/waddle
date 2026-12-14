package cmd

import (
	"encoding/json"
	"fmt"
	"os/exec"
	"path/filepath"
	"testing"

	"github.com/santhosh-tekuri/jsonschema/v6"
)

func TestLivekitUpgradeRollsBackAndSecretControllerHasStandby(t *testing.T) {
	sfu := readYAML[struct {
		Spec struct {
			Upgrade struct {
				Remediation struct {
					Retries              int    `yaml:"retries"`
					Strategy             string `yaml:"strategy"`
					RemediateLastFailure bool   `yaml:"remediateLastFailure"`
				} `yaml:"remediation"`
			} `yaml:"upgrade"`
		} `yaml:"spec"`
	}](t, gitOpsPath("livekit-sfu", "helmrelease.yaml"))
	r := sfu.Spec.Upgrade.Remediation
	if r.Retries <= 0 || r.Strategy != "rollback" || !r.RemediateLastFailure {
		t.Errorf("expected bounded retries with rollback after the final attempt, got %+v", r)
	}
	eso := readYAML[struct {
		Spec struct {
			Values struct {
				ReplicaCount int  `yaml:"replicaCount"`
				LeaderElect  bool `yaml:"leaderElect"`
			} `yaml:"values"`
		} `yaml:"spec"`
	}](t, gitOpsPath("external-secrets", "helmrelease.yaml"))
	if eso.Spec.Values.ReplicaCount < 2 || !eso.Spec.Values.LeaderElect {
		t.Errorf("expected at least two External Secrets controllers with leader election, got %+v", eso.Spec.Values)
	}
}

func TestLivekitSchemaRejectsInvalidProductionResources(t *testing.T) {
	validate := livekitSchemaValidator(t)
	for _, resource := range []map[string]any{
		{"apiVersion": "apps/v1", "kind": "Deployment", "spec": map[string]any{"replicas": "many"}},
		{"apiVersion": "v1", "kind": "Service", "spec": map[string]any{"porst": []any{}}},
		{"apiVersion": "cilium.io/v2", "kind": "CiliumNetworkPolicy", "spec": map[string]any{"ingress": "all"}},
		{"apiVersion": "unsupported/v1", "kind": "Service"},
	} {
		if err := validate(resource); err == nil {
			t.Errorf("schema accepted invalid resource: %v", resource)
		}
	}
}

// Use the OpenAPI snapshots and Cilium CRD shipped with the modules pinned in
// go.mod. No kubeconfig, cluster access or floating schema download is needed.
func livekitSchemaValidator(t *testing.T) func(map[string]any) error {
	t.Helper()
	moduleDir := func(module string) string {
		out, err := exec.Command("go", "mod", "download", "-json", module).Output()
		if err != nil {
			t.Fatalf("resolve pinned %s schemas: %v\n%s", module, err, out)
		}
		var m struct{ Dir string }
		if err := json.Unmarshal(out, &m); err != nil || m.Dir == "" {
			t.Fatalf("missing module directory for %s: %v", module, err)
		}
		return m.Dir
	}

	c := jsonschema.NewCompiler()
	add := func(name string, doc any) {
		strictObjects(doc)
		if err := c.AddResource(name, doc); err != nil {
			t.Fatal(err)
		}
	}
	base := filepath.Join(moduleDir("k8s.io/client-go"), "openapi/openapitest/testdata")
	for _, name := range []string{"api__v1", "apis__apps__v1"} {
		doc := readYAML[map[string]any](t, filepath.Join(base, name+"_openapi.json"))
		add(name, doc)
	}
	crd := readYAML[struct {
		Spec struct {
			Versions []struct {
				Name   string `yaml:"name"`
				Schema struct {
					OpenAPI map[string]any `yaml:"openAPIV3Schema"`
				} `yaml:"schema"`
			} `yaml:"versions"`
		} `yaml:"spec"`
	}](t, filepath.Join(moduleDir("github.com/cilium/cilium"), "pkg/k8s/apis/cilium.io/client/crds/v2/ciliumnetworkpolicies.yaml"))
	for _, version := range crd.Spec.Versions {
		if version.Name == "v2" {
			add("cilium", version.Schema.OpenAPI)
		}
	}
	return func(resource map[string]any) error {
		kind, _ := resource["kind"].(string)
		var ref string
		switch resource["apiVersion"] {
		case "v1":
			ref = "api__v1#/components/schemas/io.k8s.api.core.v1." + kind
		case "apps/v1":
			ref = "apis__apps__v1#/components/schemas/io.k8s.api.apps.v1." + kind
		case "cilium.io/v2":
			if kind != "CiliumNetworkPolicy" {
				return fmt.Errorf("unexpected Cilium kind %q", kind)
			}
			ref = "cilium"
		default:
			return fmt.Errorf("unsupported API version %v", resource["apiVersion"])
		}
		schema, err := c.Compile(ref)
		if err != nil {
			return err
		}
		return schema.Validate(resource)
	}
}

// Reject misspellings in structured fields but preserve free-form maps such
// as labels and annotations, and partial constraints inside anyOf branches.
func strictObjects(node any) {
	switch n := node.(type) {
	case map[string]any:
		if n["type"] == "object" && n["properties"] != nil && n["additionalProperties"] == nil {
			n["additionalProperties"] = false
		}
		for _, v := range n {
			strictObjects(v)
		}
	case []any:
		for _, v := range n {
			strictObjects(v)
		}
	}
}

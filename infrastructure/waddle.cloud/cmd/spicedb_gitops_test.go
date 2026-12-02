package cmd

import (
	"os"
	"path/filepath"
	"slices"
	"testing"

	"gopkg.in/yaml.v3"
)

type resourceKustomization struct {
	Resources []string `yaml:"resources"`
}

type externalSecretManifest struct {
	Spec struct {
		Data []struct {
			SecretKey string `yaml:"secretKey"`
			RemoteRef struct {
				Key      string `yaml:"key"`
				Property string `yaml:"property"`
			} `yaml:"remoteRef"`
		} `yaml:"data"`
	} `yaml:"spec"`
}

func gitOpsPath(parts ...string) string {
	allParts := append([]string{"..", "gitops"}, parts...)
	return filepath.Join(allParts...)
}

func readYAML[T any](t *testing.T, path string) T {
	t.Helper()

	content, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}

	var manifest T
	if err := yaml.Unmarshal(content, &manifest); err != nil {
		t.Fatalf("unmarshal %s: %v", path, err)
	}

	return manifest
}

func externalSecretPaths(t *testing.T) []string {
	t.Helper()

	paths, err := filepath.Glob(gitOpsPath("waddle-server", "*external-secret.yaml"))
	if err != nil {
		t.Fatalf("glob external secrets: %v", err)
	}
	if len(paths) == 0 {
		t.Fatal("waddle-server gitops has no ExternalSecret manifests")
	}

	return paths
}

func TestGitOpsRootDoesNotSplitWaddleRuntimeStack(t *testing.T) {
	root := readYAML[resourceKustomization](t, gitOpsPath("kustomization.yaml"))
	for _, forbidden := range []string{
		"kustomization-infra-cloudnative-pg-cluster.yaml",
		"kustomization-infra-spicedb.yaml",
	} {
		if slices.Contains(root.Resources, forbidden) {
			t.Fatalf("root gitops kustomization still splits runtime stack via %q: %#v", forbidden, root.Resources)
		}
	}
}

func TestWaddleServerGitOpsUsesRuntimeSpiceDBSecretsOnly(t *testing.T) {
	waddleServer := readYAML[resourceKustomization](t, gitOpsPath("waddle-server", "kustomization.yaml"))
	for _, expected := range []string{
		"spicedb-postgres-app-user-external-secret.yaml",
		"spicedb-config-external-secret.yaml",
		"spicedb-postgres-cluster.yaml",
		"spicedb-cluster.yaml",
	} {
		if !slices.Contains(waddleServer.Resources, expected) {
			t.Fatalf("waddle-server kustomization missing %q: %#v", expected, waddleServer.Resources)
		}
	}
	for _, removed := range []string{
		"external-secret.yaml",
		"spicedb-external-secret.yaml",
	} {
		if slices.Contains(waddleServer.Resources, removed) {
			t.Fatalf("waddle-server kustomization still references removed runtime secret %q", removed)
		}
	}

	spicedbConfigSecret := readYAML[externalSecretManifest](t, gitOpsPath("waddle-server", "spicedb-config-external-secret.yaml"))
	foundSpicedbPresharedKey := false
	for _, entry := range spicedbConfigSecret.Spec.Data {
		if entry.SecretKey != "preshared_key" {
			continue
		}
		foundSpicedbPresharedKey = true
		if entry.RemoteRef.Key != "server-runtime-production" || entry.RemoteRef.Property != "spicedb-preshared-key" {
			t.Fatalf("spicedb preshared remote ref = %#v, want server-runtime-production/spicedb-preshared-key", entry)
		}
	}
	if !foundSpicedbPresharedKey {
		t.Fatalf("spicedb-config ExternalSecret missing preshared_key mapping: %#v", spicedbConfigSecret.Spec.Data)
	}
}

func TestWaddleServerExternalSecretsDoNotUseDefaultPasswordField(t *testing.T) {
	for _, path := range externalSecretPaths(t) {
		manifest := readYAML[externalSecretManifest](t, path)
		for _, entry := range manifest.Spec.Data {
			if entry.RemoteRef.Property == "password" {
				t.Fatalf("%s maps %s from the 1Password default password field", path, entry.SecretKey)
			}
		}
	}
}

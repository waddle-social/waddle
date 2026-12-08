package cmd

import (
	"os"
	"path/filepath"
	"testing"

	"gopkg.in/yaml.v3"
)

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

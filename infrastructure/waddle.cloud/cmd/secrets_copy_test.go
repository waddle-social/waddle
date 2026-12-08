package cmd

import (
	"context"
	"reflect"
	"testing"

	"github.com/waddle-social/waddle/infrastructure/waddle.cloud/internal/config"
)

func TestCopyBootstrapSecretsMapsSharedAndClusterPaths(t *testing.T) {
	src := &persistentFakeSecretStore{values: map[string]map[string]string{
		"/projects/waddle-social": {
			"SCW_ACCESS_KEY":            "scw",
			"ONEPASSWORD_CONNECT_TOKEN": "retired",
		},
		"/projects/waddle-social/production": {"TALOSCONFIG_YAML": "talos:\n  multi: line\n"},
	}}
	dst := &persistentFakeSecretStore{}
	cfg := &config.Config{Environment: "production"}
	cfg.Secrets.SecretPath = "/bootstrap"

	copied, err := copyBootstrapSecrets(context.Background(), src, dst, "/projects/waddle-social/", cfg)
	if err != nil {
		t.Fatal(err)
	}

	want := map[string]map[string]string{
		"/bootstrap":            {"SCW_ACCESS_KEY": "scw"},
		"/bootstrap/production": {"TALOSCONFIG_YAML": "talos:\n  multi: line\n"},
	}
	if !reflect.DeepEqual(dst.values, want) {
		t.Fatalf("copied values = %#v, want %#v", dst.values, want)
	}
	if wantLines := []string{"/bootstrap SCW_ACCESS_KEY", "/bootstrap/production TALOSCONFIG_YAML"}; !reflect.DeepEqual(copied, wantLines) {
		t.Fatalf("copied lines = %v, want %v", copied, wantLines)
	}
}

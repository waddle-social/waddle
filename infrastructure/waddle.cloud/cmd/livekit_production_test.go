package cmd

import (
	"slices"
	"testing"
)

type externalSecret struct {
	Metadata struct {
		Namespace string `yaml:"namespace"`
	} `yaml:"metadata"`
	Spec struct {
		SecretStoreRef struct {
			Kind string `yaml:"kind"`
			Name string `yaml:"name"`
		} `yaml:"secretStoreRef"`
		Target struct {
			Name     string `yaml:"name"`
			Template struct {
				Data map[string]string `yaml:"data"`
			} `yaml:"template"`
		} `yaml:"target"`
		Data []struct {
			SecretKey string `yaml:"secretKey"`
			RemoteRef struct {
				Key string `yaml:"key"`
			} `yaml:"remoteRef"`
		} `yaml:"data"`
	} `yaml:"spec"`
}

// source is the Infisical key that fills one key of the Secret.
func (s externalSecret) source(t *testing.T, key string) string {
	t.Helper()
	for _, item := range s.Spec.Data {
		if item.SecretKey == key {
			return item.RemoteRef.Key
		}
	}
	t.Fatalf("Secret %s has no key %s", s.Spec.Target.Name, key)
	return ""
}

// livekitExternalSecret reads a manifest that Flux applies next to the SFU.
func livekitExternalSecret(t *testing.T, file string) externalSecret {
	t.Helper()
	kustomization := readYAML[struct {
		Resources []string `yaml:"resources"`
	}](t, gitOpsPath("livekit-sfu", "kustomization.yaml"))
	if !slices.Contains(kustomization.Resources, file) {
		t.Fatalf("the Kustomization does not apply %s", file)
	}
	secret := readYAML[externalSecret](t, gitOpsPath("livekit-sfu", file))
	if secret.Metadata.Namespace != "livekit" {
		t.Fatalf("%s is in namespace %q, not the SFU's", file, secret.Metadata.Namespace)
	}
	return secret
}

// Coturn checks the credentials that the Waddle server mints, so both must
// read one shared secret.
func TestLivekitProductionTurnSecretIsTheServers(t *testing.T) {
	turn := livekitExternalSecret(t, "turn-auth-external-secret.yaml")
	server := readYAML[externalSecret](t, gitOpsPath("waddle-next", "livekit-external-secret.yaml"))
	if turn.Spec.SecretStoreRef != server.Spec.SecretStoreRef {
		t.Fatalf("coturn reads %+v, the server %+v", turn.Spec.SecretStoreRef, server.Spec.SecretStoreRef)
	}
	if got, want := turn.source(t, "shared-secret"), server.source(t, "LIVEKIT_TURN_SHARED_SECRET"); got != want {
		t.Fatalf("coturn's shared secret comes from %q, the server's from %q", got, want)
	}
}

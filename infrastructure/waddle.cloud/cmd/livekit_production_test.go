package cmd

import (
	"slices"
	"strconv"
	"strings"
	"testing"

	appsv1 "k8s.io/api/apps/v1"
	corev1 "k8s.io/api/core/v1"
	"sigs.k8s.io/yaml"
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

// renderLivekitProduction renders the chart with the production values.
func renderLivekitProduction(t *testing.T) map[string]map[string]any {
	t.Helper()
	out, err := renderLivekitRelease(t, "livekit-sfu", livekitProductionArgs(t)...)
	if err != nil {
		t.Fatalf("render production values: %v\n%s", err, out)
	}
	return livekitObjects(t, out)
}

// Clients get coturn's address from the server and from the SFU, and reach it
// through the Gateway's route or a NodePort. All of them must name one coturn.
func TestLivekitProductionTurnAddressesAgree(t *testing.T) {
	server := readYAML[externalSecret](t, gitOpsPath("waddle-next", "livekit-external-secret.yaml")).Spec.Target.Template.Data
	host := server["LIVEKIT_TURN_HOST"]
	port := func(key string) int {
		value, err := strconv.Atoi(server[key])
		if err != nil {
			t.Fatalf("%s: %v", key, err)
		}
		return value
	}
	tlsPort, udpPort := port("LIVEKIT_TURN_TLS_PORT"), port("LIVEKIT_TURN_UDP_PORT")
	if _, set := server["LIVEKIT_TURN_TTL_SECONDS"]; set {
		t.Fatal("the server sets its own TURN lifetime: compare it with coturn.ttlSeconds here")
	}

	objects := renderLivekitProduction(t)
	config := livekitObject[corev1.ConfigMap](t, objects, "ConfigMap/livekit-sfu")
	var sfu struct {
		RTC struct {
			TurnServers []struct {
				Host     string `json:"host"`
				Port     int    `json:"port"`
				Protocol string `json:"protocol"`
				TTL      int    `json:"ttl"`
			} `json:"turn_servers"`
		} `json:"rtc"`
		Turn struct {
			Enabled bool `json:"enabled"`
		} `json:"turn"`
	}
	if err := yaml.Unmarshal([]byte(config.Data["config.yaml"]), &sfu); err != nil {
		t.Fatal(err)
	}
	if sfu.Turn.Enabled {
		t.Fatal("the SFU still runs its embedded TURN, which refuses the server's credentials")
	}
	want := map[string]int{"udp": udpPort, "tls": tlsPort}
	if len(sfu.RTC.TurnServers) != len(want) {
		t.Fatalf("the SFU advertises %+v, want one server for each of %v", sfu.RTC.TurnServers, want)
	}
	for _, turn := range sfu.RTC.TurnServers {
		if turn.Host != host || turn.Port != want[turn.Protocol] || turn.TTL != turnCredentialTTLSeconds {
			t.Errorf("the SFU advertises %+v, the server %s on %v for %d s", turn, host, want, turnCredentialTTLSeconds)
		}
	}

	udp := livekitObject[corev1.Service](t, objects, "Service/livekit-sfu-turn-udp").Spec.Ports[0]
	if int(udp.NodePort) != udpPort {
		t.Errorf("TURN/UDP is on NodePort %d, the server advertises %d", udp.NodePort, udpPort)
	}
	route := readYAML[struct {
		Spec struct {
			Hostnames []string `yaml:"hostnames"`
			Rules     []struct {
				BackendRefs []struct {
					Name string `yaml:"name"`
					Port int32  `yaml:"port"`
				} `yaml:"backendRefs"`
			} `yaml:"rules"`
		} `yaml:"spec"`
	}](t, gitOpsPath("livekit-sfu", "tlsroute.yaml"))
	backend := route.Spec.Rules[0].BackendRefs[0]
	tls := livekitObject[corev1.Service](t, objects, "Service/"+backend.Name).Spec.Ports[0]
	if !slices.Equal(route.Spec.Hostnames, []string{host}) || tls.Port != backend.Port {
		t.Errorf("the TLS route sends %v to %s:%d, which listens on %d", route.Spec.Hostnames, backend.Name, backend.Port, tls.Port)
	}
}

func TestLivekitProductionPodsReadTheTurnSecret(t *testing.T) {
	want := livekitExternalSecret(t, "turn-auth-external-secret.yaml").Spec.Target.Name
	objects := renderLivekitProduction(t)
	for _, name := range []string{"livekit-sfu", "livekit-sfu-turn"} {
		var mounted []string
		for _, volume := range livekitObject[appsv1.Deployment](t, objects, "Deployment/"+name).Spec.Template.Spec.Volumes {
			if volume.Secret != nil {
				mounted = append(mounted, volume.Secret.SecretName)
			}
		}
		if !slices.Contains(mounted, want) {
			t.Errorf("Deployment %s mounts %v, not %s", name, mounted, want)
		}
	}
}

// The store's pods take two different passwords from one Secret, from keys that
// no other service uses. The SFU must read the same ones.
func TestLivekitProductionStoreReadsItsOwnPasswords(t *testing.T) {
	secret := livekitExternalSecret(t, "store-auth-external-secret.yaml")
	password, sentinel := secret.source(t, "password"), secret.source(t, "sentinel-password")
	if password == sentinel {
		t.Fatalf("the data pods and the sentinels share the password %s", password)
	}
	objects := renderLivekitProduction(t)
	for _, env := range livekitSFUContainer(t, objects, "livekit-sfu").Env {
		if strings.HasPrefix(env.Name, "LIVEKIT_REDIS_") && env.ValueFrom.SecretKeyRef.Name != secret.Spec.Target.Name {
			t.Errorf("the SFU reads %s from Secret %s", env.Name, env.ValueFrom.SecretKeyRef.Name)
		}
	}
	for _, name := range []string{"livekit-sfu-store", "livekit-sfu-store-sentinel"} {
		pods := livekitObject[appsv1.StatefulSet](t, objects, "StatefulSet/"+name)
		for _, env := range pods.Spec.Template.Spec.Containers[0].Env {
			if env.ValueFrom == nil || env.ValueFrom.SecretKeyRef == nil {
				continue
			}
			if ref := env.ValueFrom.SecretKeyRef; ref.Name != secret.Spec.Target.Name {
				t.Errorf("%s reads %s from Secret %s, not %s", name, env.Name, ref.Name, secret.Spec.Target.Name)
			} else {
				secret.source(t, ref.Key)
			}
		}
		if class := pods.Spec.VolumeClaimTemplates[0].Spec.StorageClassName; class == nil || *class != "openebs-mayastor" {
			t.Errorf("%s must name its storage class: Kubernetes refuses to change it later", name)
		}
	}
}

package turnprobe

import (
	"context"
	"crypto/hmac"
	"crypto/sha1"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"errors"
	"fmt"
	"net/netip"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"
)

func TestRESTCredentialVector(t *testing.T) {
	username, password := mintRESTCredential("turn-trial-vector", "alice@example.test/desktop", time.Unix(1700000000, 0))
	// Fixed coturn REST vector generated independently with OpenSSL.
	if username != "1700000000:alice@example.test/desktop" || password != "0/IxjTjpmeRMh6GkgxNM46lpPrc=" {
		t.Fatal("credential does not match the coturn REST vector")
	}
}

// Match waddle-sfu's TURN REST issuer using the expiry and LiveKit identity.
func mintRESTCredential(secret, identity string, expiry time.Time) (username, password string) {
	username = strconv.FormatInt(expiry.Unix(), 10) + ":" + identity
	mac := hmac.New(sha1.New, []byte(secret))
	_, _ = mac.Write([]byte(username))
	return username, base64.StdEncoding.EncodeToString(mac.Sum(nil))
}

func TestVerifyRelayAgainstCoturn(t *testing.T) {
	if os.Getenv("TURNPROBE_TEST_PEER") == "" {
		t.Skip("run scripts/coturn-trial/trial.sh for the rendered coturn fixture")
	}
	peer := fixturePeer(t, "TURNPROBE_TEST_PEER")
	denied := fixturePeer(t, "TURNPROBE_TEST_DENIED_PEER")
	secret, err := os.ReadFile(os.Getenv("TURNPROBE_TEST_SECRET_FILE"))
	if err != nil || len(secret) == 0 {
		t.Fatalf("read fixture secret: %v", err)
	}
	now := time.Now()
	username, password := mintRESTCredential(string(secret), "trial@example.test/probe", now.Add(time.Minute))
	expiredUsername, expiredPassword := mintRESTCredential(string(secret), "trial@example.test/probe", now.Add(-time.Minute))
	udp := RelayConfig{ServerAddr: os.Getenv("TURNPROBE_TEST_UDP_ADDR"), Transport: UDP, Username: username, Password: password, Peer: peer}
	tlsConfig := udp
	tlsConfig.ServerAddr = os.Getenv("TURNPROBE_TEST_TLS_ADDR")
	tlsConfig.Transport = TLS
	tlsConfig.TLSConfig = fixtureTLSConfig(t, "TURNPROBE_TEST_CA")
	for _, config := range []RelayConfig{udp, tlsConfig} {
		t.Run(string(config.Transport), func(t *testing.T) {
			if _, err := VerifyRelay(t.Context(), config); err != nil {
				t.Fatalf("authenticated bidirectional relay: %v", err)
			}
			t.Run("allocate-only", func(t *testing.T) {
				allocation := config
				allocation.AllocateOnly = true
				// The allowed peer has no listener on this port.
				allocation.Peer = netip.AddrPortFrom(peer.Addr(), peer.Port()+1)
				ctx, cancel := context.WithTimeout(t.Context(), 2*time.Second)
				defer cancel()
				if _, err := VerifyRelay(ctx, allocation); err != nil {
					t.Fatalf("allocation and permission without echo: %v", err)
				}

				wrong := allocation
				wrong.Password = "incorrect-password"
				assertCoturnRejection(t, wrong, allocate, 401)

				blocked := allocation
				blocked.Peer = denied
				assertCoturnRejection(t, blocked, createPermission, 403)
			})
			t.Run("wrong-credentials", func(t *testing.T) {
				wrong := config
				wrong.Password = "incorrect-password"
				assertCoturnRejection(t, wrong, allocate, 401)
			})
			t.Run("expired-credentials", func(t *testing.T) {
				expired := config
				expired.Username, expired.Password = expiredUsername, expiredPassword
				assertCoturnRejection(t, expired, allocate, 401)
			})
			t.Run("denied-peer", func(t *testing.T) {
				blocked := config
				blocked.Peer = denied
				assertCoturnRejection(t, blocked, createPermission, 403)
			})
		})
	}
	t.Run("untrusted-certificate", func(t *testing.T) {
		untrusted := tlsConfig
		untrusted.TLSConfig = &tls.Config{RootCAs: x509.NewCertPool(), ServerName: "localhost", MinVersion: tls.VersionTLS12}
		_, err := VerifyRelay(t.Context(), untrusted)
		var authorityError x509.UnknownAuthorityError
		if !errors.As(err, &authorityError) {
			t.Fatalf("expected an untrusted certificate error, got %v", err)
		}
	})
	dir := os.Getenv("TURNPROBE_TEST_DRAIN_DIR")
	if dir == "" {
		t.Fatal("missing trial handshake directory")
	}
	if !t.Run("certificate-renewal", func(t *testing.T) {
		renewed := tlsConfig
		renewed.TLSConfig = fixtureTLSConfig(t, "TURNPROBE_TEST_RENEWED_CA")
		_, err := verifyRelay(t.Context(), tlsConfig, func(ctx context.Context) error {
			if err := os.WriteFile(filepath.Join(dir, "renewing"), nil, 0600); err != nil {
				return err
			}
			return waitForRenewedCertificate(ctx, renewed)
		})
		if err != nil {
			t.Fatalf("certificate renewal must preserve an active TLS allocation: %v", err)
		}
	}) {
		return
	}
	t.Run("drain", func(t *testing.T) {
		_, err := verifyRelay(t.Context(), udp, func(ctx context.Context) error {
			if err := os.WriteFile(filepath.Join(dir, "allocated"), nil, 0600); err != nil {
				return err
			}
			if err := waitForMarker(ctx, filepath.Join(dir, "draining")); err != nil {
				return err
			}
			return waitForDrain(ctx, udp)
		})
		if err != nil {
			t.Fatalf("drain must preserve an active allocation: %v", err)
		}
	})
}

func fixtureTLSConfig(t *testing.T, env string) *tls.Config {
	t.Helper()
	pem, err := os.ReadFile(os.Getenv(env))
	if err != nil {
		t.Fatal(err)
	}
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(pem) {
		t.Fatalf("invalid trial CA (%s)", env)
	}
	return &tls.Config{RootCAs: roots, ServerName: "localhost", MinVersion: tls.VersionTLS12}
}

func waitForRenewedCertificate(ctx context.Context, config RelayConfig) error {
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		conn, err := dialRelay(ctx, config)
		if err == nil {
			return conn.Close()
		}
		select {
		case <-ctx.Done():
			return fmt.Errorf("new TLS connection did not get the renewed certificate: %w", err)
		case <-ticker.C:
		}
	}
}

func fixturePeer(t *testing.T, env string) netip.AddrPort {
	t.Helper()
	peer, err := netip.ParseAddrPort(os.Getenv(env))
	if err != nil {
		t.Fatalf("invalid fixture peer (%s): %v", env, err)
	}
	return peer
}

func assertCoturnRejection(t *testing.T, config RelayConfig, method uint16, code int) {
	t.Helper()
	_, err := VerifyRelay(t.Context(), config)
	var rejection *turnRejection
	if !errors.As(err, &rejection) || rejection.method != method || rejection.code != code {
		t.Fatalf("expected TURN method %#04x to be refused with code %d, got %v", method, code, err)
	}
}

func waitForMarker(ctx context.Context, path string) error {
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

func waitForDrain(ctx context.Context, config RelayConfig) error {
	ticker := time.NewTicker(100 * time.Millisecond)
	defer ticker.Stop()
	for {
		_, err := VerifyRelay(ctx, config)
		if err != nil {
			var rejection *turnRejection
			if errors.As(err, &rejection) && rejection.method == allocate && rejection.code == 403 {
				return nil
			}
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

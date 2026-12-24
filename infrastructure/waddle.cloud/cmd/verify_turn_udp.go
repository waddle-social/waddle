package cmd

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"os"
	"time"

	"github.com/spf13/cobra"
	"github.com/waddle-social/waddle/infrastructure/waddle.cloud/internal/turnprobe"
)

// defaultTurnUDPAddr is the production LiveKit embedded-TURN UDP listener
// advertised to clients (turn.waddle.social, NodePort 30478/UDP). It is
// kept in lockstep with gitops/livekit-sfu/helmrelease.yaml.
const defaultTurnUDPAddr = "turn.waddle.social:30478"

var verifyTurnUDPCmd = &cobra.Command{
	Use:   "verify-turn-udp",
	Short: "Check TURN/UDP reachability or qualify an authenticated relay",
	Long: "Without --peer, send an unauthenticated STUN Binding request to check UDP listener reachability. " +
		"With --peer, specify --addr and the IP:port of a controlled UDP echo peer allowed by the qualification server. " +
		"Set TURN_USERNAME and TURN_PASSWORD for an authenticated two-way relay check over UDP or verified TLS.",
	RunE: runVerifyTurnUDP,
}

func runVerifyTurnUDP(cmd *cobra.Command, args []string) error {
	if cmd.Flags().Changed("peer") {
		if err := cobra.NoArgs(cmd, args); err != nil {
			return err
		}
		return runVerifyTURNRelay(cmd)
	}

	addr, _ := cmd.Flags().GetString("addr")
	timeout, _ := cmd.Flags().GetDuration("timeout")

	reflexive, err := turnprobe.Probe(udpRoundTripper(addr, timeout))
	if err != nil {
		return fmt.Errorf("TURN/UDP relay at %s is NOT reachable: %w", addr, err)
	}

	fmt.Fprintf(cmd.OutOrStdout(),
		"TURN/UDP relay at %s is reachable; server-reflexive address %s\n", addr, reflexive)
	return nil
}

// udpRoundTripper returns a turnprobe.RoundTripper that performs one
// request/response exchange against addr over UDP, bounded by timeout.
func udpRoundTripper(addr string, timeout time.Duration) turnprobe.RoundTripper {
	return func(request []byte) ([]byte, error) {
		conn, err := net.DialTimeout("udp", addr, timeout)
		if err != nil {
			return nil, fmt.Errorf("dial udp %s: %w", addr, err)
		}
		defer conn.Close()

		if err := conn.SetDeadline(time.Now().Add(timeout)); err != nil {
			return nil, err
		}
		if _, err := conn.Write(request); err != nil {
			return nil, fmt.Errorf("write request: %w", err)
		}

		// Correlate the reply to the request: a connected UDP socket still
		// admits stray/stale datagrams from the same peer, so discard any
		// whose transaction id does not match and keep reading until the
		// deadline rather than reporting a false "unreachable".
		var want [12]byte
		copy(want[:], request[8:20])
		buf := make([]byte, 1500)
		for {
			n, err := conn.Read(buf)
			if err != nil {
				return nil, fmt.Errorf("read response: %w", err)
			}
			if n >= 20 && [12]byte(buf[8:20]) == want {
				return append([]byte(nil), buf[:n]...), nil
			}
		}
	}
}

func runVerifyTURNRelay(cmd *cobra.Command) error {
	timeout, _ := cmd.Flags().GetDuration("timeout")
	if timeout <= 0 || timeout > 10*time.Second {
		return errors.New("timeout must be greater than zero and at most 10s")
	}
	username, password := os.Getenv("TURN_USERNAME"), os.Getenv("TURN_PASSWORD")
	if username == "" || password == "" {
		return errors.New("TURN_USERNAME and TURN_PASSWORD environment variables are required")
	}
	peerText, _ := cmd.Flags().GetString("peer")
	peer, err := netip.ParseAddrPort(peerText)
	if err != nil {
		return errors.New("peer must name an explicit controlled UDP echo peer IP:port")
	}
	transportText, _ := cmd.Flags().GetString("transport")
	transport := turnprobe.Transport(transportText)
	if transport != turnprobe.UDP && transport != turnprobe.TLS {
		return errors.New("transport must be udp or tls")
	}
	address, _ := cmd.Flags().GetString("addr")
	if !cmd.Flags().Changed("addr") || address == "" {
		return errors.New("addr must name the TURN host and port")
	}
	config := turnprobe.RelayConfig{ServerAddr: address, Transport: transport, Username: username, Password: password, Peer: peer}
	caFile, _ := cmd.Flags().GetString("ca")
	if caFile != "" {
		if transport != turnprobe.TLS {
			return errors.New("ca is only valid for TLS transport")
		}
		pem, err := os.ReadFile(caFile)
		if err != nil {
			return fmt.Errorf("read TURN qualification CA: %w", err)
		}
		roots, err := x509.SystemCertPool()
		if err != nil {
			return fmt.Errorf("read system TLS roots: %w", err)
		}
		if !roots.AppendCertsFromPEM(pem) {
			return errors.New("TURN qualification CA has no valid PEM certificates")
		}
		config.TLSConfig = &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}
	}
	ctx, cancel := context.WithTimeout(cmd.Context(), timeout)
	defer cancel()
	result, err := turnprobe.VerifyRelay(ctx, config)
	if err != nil {
		return fmt.Errorf("verify TURN/%s authenticated bidirectional relay at %s: %w", transport, address, err)
	}
	_, err = fmt.Fprintf(cmd.OutOrStdout(), "TURN/%s authenticated bidirectional relay at %s verified through %s to controlled peer %s\n", transport, address, result.RelayedAddr, peer)
	return err
}

func init() {
	verifyTurnUDPCmd.Flags().String("addr", defaultTurnUDPAddr, "host:port of the TURN/UDP listener to probe")
	verifyTurnUDPCmd.Flags().Duration("timeout", 3*time.Second, "Binding round-trip timeout or total authenticated relay deadline (up to 10s)")
	verifyTurnUDPCmd.Flags().String("transport", "udp", "client-to-TURN transport with --peer: udp or tls")
	verifyTurnUDPCmd.Flags().String("peer", "", "controlled UDP echo peer IP:port for an isolated authenticated relay check")
	verifyTurnUDPCmd.Flags().String("ca", "", "additional PEM CA certificate for an isolated TLS qualification server")
	rootCmd.AddCommand(verifyTurnUDPCmd)
}

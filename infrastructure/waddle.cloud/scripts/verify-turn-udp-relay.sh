#!/usr/bin/env bash
# Check TURN/UDP listener reachability with an unauthenticated STUN Binding.
# Pass a bare host:port or --addr. The default is turn.waddle.social:30478.
#   ./scripts/verify-turn-udp-relay.sh [host:port]
#
# To verify authenticated relay in an isolated trial environment,
# set TURN_USERNAME and TURN_PASSWORD and pass an allowed UDP echo peer.
#   ./scripts/verify-turn-udp-relay.sh --addr turn.test:3478 --peer 192.0.2.10:30882
#   ./scripts/verify-turn-udp-relay.sh --transport tls --addr turn.test:443 \
#     --peer 192.0.2.10:30882 --ca trial-ca.pem
#
# For a deployed release, use --allocate-only with the SFU IP:port as --peer.
#
# For the isolated trial, run scripts/coturn-trial/trial.sh.
set -euo pipefail

module_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$module_dir"

if [[ $# -gt 0 && $1 != -* ]]; then
  addr="$1"
  shift
  set -- --addr "$addr" "$@"
fi

for arg in "$@"; do
  case "$arg" in
    --peer|--peer=*|--allocate-only|--allocate-only=*|--help|-h) exec go run . verify-turn-udp "$@" ;;
  esac
done

echo "==> Probing TURN/UDP listener reachability"
reachable=0
if go run . verify-turn-udp "$@"; then
  reachable=1
fi

cat <<'CHECKLIST'

==> Telemetry cross-check (call-media relay-rate, established by #996/#998)

A successful Binding probe confirms the UDP listener is reachable from this
host. For actual calls, use the Faro call-media telemetry to compare the share
of succeeded ICE candidate pairs using a TCP relay against the pre-change
baseline. Check the transport (UDP or TCP) and candidate type (host, srflx, or
relay) for published and subscribed calls.

If the probe reports NOT reachable, check in order:
  1. TURN/UDP Service: verify the release's TURN/UDP NodePort and port mapping.
  2. External IP and DNS: verify the TURN hostname resolves to the intended address.
  3. Network path: verify the configured UDP port from your test host.
  4. Relay range: for embedded TURN, verify the media path uses the configured
     livekit.turn.relay_range_start and livekit.turn.relay_range_end.
  5. Probe compatibility: verify the embedded TURN server answers
     unauthenticated STUN Binding requests after a LiveKit upgrade.

CHECKLIST

if [[ "$reachable" -eq 1 ]]; then
  echo "==> TURN/UDP relay reachable from this host."
else
  echo "==> TURN/UDP relay NOT reachable from this host. See the checklist above." >&2
  exit 1
fi

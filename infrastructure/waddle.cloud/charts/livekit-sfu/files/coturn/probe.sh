#!/bin/sh
set -eu

udp_binding() {
    turnutils_stunclient -t 1000 -p "$1" "$POD_IP" >/dev/null
}

tls_handshake() {
    timeout 3 openssl s_client -brief -connect "$POD_IP:$1" \
        -no-CAfile -no-CApath -no-CAstore </dev/null >/dev/null 2>&1
}

case "$1" in
    startup) udp_binding "$2" && tls_handshake "$3" ;;
    readiness) tls_handshake "$2" ;;
    liveness) udp_binding "$2" ;;
    *) echo "unknown coturn probe: $1" >&2; exit 1 ;;
esac

#!/bin/sh
set -eu
kill -0 "$(cat /tmp/turnserver.pid)"
timeout 3 openssl s_client -connect "$POD_IP:$1" \
  -servername "$2" -verify_hostname "$2" -verify_return_error \
  -CAfile "${SSL_CERT_FILE:-/etc/ssl/certs/ca-certificates.crt}" \
  </dev/null >/dev/null 2>&1

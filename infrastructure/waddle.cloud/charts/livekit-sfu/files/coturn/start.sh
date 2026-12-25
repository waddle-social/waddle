#!/bin/sh
set -eu
umask 077

case "$POD_IP" in
  ''|*[!0-9.]*) echo "coturn requires an IPv4 pod address" >&2; exit 1 ;;
esac
secret_file=/etc/coturn/shared/shared-secret
secret=$(cat "$secret_file")
case "$secret" in
  ''|*[!A-Za-z0-9._~+/=-]*) echo "invalid TURN shared secret format" >&2; exit 1 ;;
esac
if [ "$(wc -c < "$secret_file")" -ne "${#secret}" ]; then
  echo "invalid TURN shared secret format" >&2
  exit 1
fi

cat /etc/coturn/base/turnserver.conf > /tmp/turnserver.conf
printf '\nstatic-auth-secret=%s\nlistening-ip=%s\nrelay-ip=%s\n' \
  "$secret" "$POD_IP" "$POD_IP" >> /tmp/turnserver.conf

tls_dir=/etc/coturn/tls
poll_seconds=${COTURN_CERT_POLL_SECONDS:-60}
case "$poll_seconds" in
  *[!0-9]*) poll_seconds=60 ;;
esac
[ "$poll_seconds" -gt 0 ] 2>/dev/null || poll_seconds=60

watch_certificate() {
  # Leave turnserver as PID 1. Its exit also ends the container's watcher.
  while sleep "$poll_seconds" && kill -0 "$$" 2>/dev/null; do
    generation=$(readlink "$tls_dir/..data" || true)
    current=$(sha256sum 2>/dev/null < "$tls_dir/tls.crt") || continue
    [ "$current" != "$previous" ] || continue

    # Kubelet swaps ..data atomically. Check that it stayed on the same
    # generation and that the mounted certificate and key match.
    cert_pub=$(openssl x509 -in "$tls_dir/tls.crt" -pubkey -noout 2>/dev/null) || continue
    key_pub=$(openssl pkey -in "$tls_dir/tls.key" -pubout 2>/dev/null) || continue
    [ -n "$cert_pub" ] && [ "$cert_pub" = "$key_pub" ] || continue
    [ "$generation" = "$(readlink "$tls_dir/..data" || true)" ] || continue
    [ "$current" = "$(sha256sum 2>/dev/null < "$tls_dir/tls.crt")" ] || continue

    kill -USR2 "$$" 2>/dev/null || break
    previous=$current
  done
}
previous=$(sha256sum < "$tls_dir/tls.crt")
watch_certificate &
exec turnserver -l stdout -c /tmp/turnserver.conf

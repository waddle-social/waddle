#!/bin/sh
set -eu
pid="$(cat /tmp/turnserver.pid)"
kill -USR1 "$pid"
# Kubernetes sends SIGTERM when preStop returns. Wait for the last allocation.
while kill -0 "$pid" 2>/dev/null; do sleep 1; done

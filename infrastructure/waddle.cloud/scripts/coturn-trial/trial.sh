#!/usr/bin/env bash
# Run the chart's pinned coturn and scripts in an isolated Docker network.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
fixture="$(mktemp -d "${TMPDIR:-/tmp}/waddle-coturn-trial.XXXXXX")"
network=""
turn=""
probe=""
containers=()
cleanup() {
  local status=$?
  if (( status != 0 )); then
    [[ -z "$probe" ]] || docker logs "$probe" >&2 || true
    if [[ -n "$turn" ]] && docker logs "$turn" >"$fixture/turn.log" 2>&1 &&
      ! grep -Fq -f "$fixture/shared/shared-secret" "$fixture/turn.log"; then
      docker inspect -f 'coturn state: {{.State.Status}}, exit code: {{.State.ExitCode}}' "$turn" >&2 || true
      cat "$fixture/turn.log" >&2
    fi
  fi
  for container in ${containers[@]+"${containers[@]}"}; do
    docker rm -f "$container" >/dev/null 2>&1 || true
  done
  [[ -z "$network" ]] || docker network rm "$network" >/dev/null 2>&1 || true
  rm -rf "$fixture"
}
trap cleanup EXIT

create_container() {
  created="$(docker create --network "$network" "$@")"
  containers+=("$created")
}

container_ip() {
  docker inspect --format '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$1"
}

arch="$(docker version --format '{{.Server.Arch}}')"
mkdir -p "$fixture"/{base,tls,shared,bin,drain}
chmod 777 "$fixture/drain"
printf '%s' "$(openssl rand -hex 24)" >"$fixture/shared/shared-secret"
for version in initial renewed; do
  mkdir "$fixture/tls/$version"
  openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=localhost \
    -addext 'subjectAltName=DNS:localhost' \
    -keyout "$fixture/tls/$version/tls.key" -out "$fixture/tls/$version/tls.crt" >/dev/null 2>&1
  chmod 644 "$fixture/tls/$version/"{tls.key,tls.crt}
done
chmod 644 "$fixture/shared/shared-secret"
# The host directory bind mount stays in place while the Secret's data link changes.
ln -s initial "$fixture/tls/..data"
ln -s ..data/tls.crt "$fixture/tls/tls.crt"
ln -s ..data/tls.key "$fixture/tls/tls.key"

media_port=30882
udp_port=30478
tls_service_port=443
render() {
  helm template trial charts/livekit-sfu -f cmd/testdata/livekit-sfu/baseline.yaml \
    --set apiKeys.existingSecret=trial-api-keys \
    --set coturn.enabled=true,coturn.host=localhost,coturn.udpPort="$udp_port",coturn.nodePort="$udp_port" \
    --set coturn.tlsPort="$tls_service_port",coturn.ttlSeconds=3600,coturn.auth.existingSecret=trial-auth \
    --set livekit.rtc.udp_port="$media_port",coturn.peerIP="$1"
}

# The first render supplies the pinned image. Render again with the isolated peer's address.
container_query='select(.kind == "Deployment") | .spec.template.spec.containers[] | select(.name == "coturn")'
image="$(render 192.0.2.10 | yq -er "$container_query | .image")"
docker image inspect "$image" >/dev/null 2>&1 || docker pull "$image"
GOOS=linux GOARCH="$arch" CGO_ENABLED=0 go build -o "$fixture/bin/echo" internal/turnprobe/testdata/echo.go &
build_echo=$!
GOOS=linux GOARCH="$arch" CGO_ENABLED=0 go test -c -o "$fixture/bin/turnprobe.test" ./internal/turnprobe &
build_probe=$!
wait "$build_echo"
wait "$build_probe"

network="$(docker network create --internal "${fixture##*/}")"
peer_ips=()
for _ in allowed denied; do
  create_container --volume "$fixture/bin:/fixture:ro" --entrypoint /fixture/echo "$image" ":$media_port"
  docker start "$created" >/dev/null
  peer_ips+=("$(container_ip "$created")")
done
render "${peer_ips[0]}" >"$fixture/rendered.yaml"
for file in turnserver.conf start.sh probe.sh drain.sh; do
  yq -er "select(.kind == \"ConfigMap\") | .data.\"$file\" | select(. != null)" \
    "$fixture/rendered.yaml" >"$fixture/base/$file"
done
load_command() {
  local args argument
  args="$(yq -er "$container_query | $1[]" "$fixture/rendered.yaml")"
  rendered_command=()
  while IFS= read -r argument; do
    rendered_command+=("$argument")
  done <<<"$args"
}

# Set the same downward-API value Kubernetes supplies before invoking the rendered command.
load_command .command
# shellcheck disable=SC2016
create_container --user 65534:65534 --read-only --cap-drop ALL --cap-add NET_BIND_SERVICE \
  --sysctl net.ipv4.ip_unprivileged_port_start=1024 --security-opt no-new-privileges \
  --tmpfs /tmp:rw,mode=1777,size=16m \
  --volume "$fixture/base:/etc/coturn/base:ro" \
  --volume "$fixture/tls:/etc/coturn/tls:ro" \
  --volume "$fixture/shared:/etc/coturn/shared:ro" \
  --env COTURN_CERT_POLL_SECONDS=1 \
  --entrypoint /bin/sh "$image" \
  -ec 'export POD_IP="$(hostname -i)"; exec "$@"' sh "${rendered_command[@]}"
turn="$created"
docker start "$turn" >/dev/null
turn_ip="$(container_ip "$turn")"
deadline=$((SECONDS + 10))
load_command .startupProbe.exec.command
until docker exec --env POD_IP="$turn_ip" "$turn" "${rendered_command[@]}"; do
  if (( SECONDS >= deadline )) || [[ "$(docker inspect -f '{{.State.Running}}' "$turn")" != true ]]; then
    echo "coturn failed its rendered startup check" >&2
    exit 1
  fi
  sleep 0.2
done

for check in readiness liveness; do
  load_command ".${check}Probe.exec.command"
  docker exec --env POD_IP="$turn_ip" "$turn" "${rendered_command[@]}"
done
tls_container_port="$(yq -er "$container_query | .ports[] | select(.name == \"turn-tls\") | .containerPort" "$fixture/rendered.yaml")"

create_container --volume "$fixture/bin:/fixture/bin:ro" \
  --volume "$fixture/tls:/fixture/tls" \
  --volume "$fixture/shared:/fixture/shared:ro" \
  --volume "$fixture/drain:/fixture/drain" \
  --env TURNPROBE_TEST_UDP_ADDR="$turn_ip:$udp_port" \
  --env TURNPROBE_TEST_TLS_ADDR="$turn_ip:$tls_container_port" \
  --env TURNPROBE_TEST_PEER="${peer_ips[0]}:$media_port" \
  --env TURNPROBE_TEST_DENIED_PEER="${peer_ips[1]}:$media_port" \
  --env TURNPROBE_TEST_CA=/fixture/tls/initial/tls.crt \
  --env TURNPROBE_TEST_RENEWED_CA=/fixture/tls/renewed/tls.crt \
  --env TURNPROBE_TEST_SECRET_FILE=/fixture/shared/shared-secret \
  --env TURNPROBE_TEST_DRAIN_DIR=/fixture/drain \
  --entrypoint /fixture/bin/turnprobe.test "$image" -test.v -test.timeout=25s \
  '-test.run=^(TestRESTCredentialVector|TestVerifyRelayAgainstCoturn)$'
probe="$created"
docker start "$probe" >/dev/null
wait_for_probe_marker() {
  local marker="$1" deadline=$((SECONDS + 12))
  until [[ -f "$fixture/drain/$marker" ]]; do
    if (( SECONDS >= deadline )) || [[ "$(docker inspect -f '{{.State.Running}}' "$probe")" != true ]]; then
      echo "probe failed before writing $marker" >&2
      exit 1
    fi
    sleep 0.1
  done
}

wait_for_probe_marker renewing
# Swap the link through Docker's filesystem so both containers see the change.
docker exec --user 0:0 "$probe" /bin/sh -ec '
  cd /fixture/tls
  ln -s renewed ..data-next
  mv -fT ..data-next ..data
'
wait_for_probe_marker allocated
load_command .lifecycle.preStop.exec.command
docker exec -d "$turn" "${rendered_command[@]}"
touch "$fixture/drain/draining"
[[ "$(docker wait "$probe")" == 0 ]]
docker logs "$probe"

deadline=$((SECONDS + 10))
while [[ "$(docker inspect -f '{{.State.Running}}' "$turn")" == true ]]; do
  if (( SECONDS >= deadline )); then
    echo "coturn did not exit after the final allocation was released" >&2
    exit 1
  fi
  sleep 0.2
done
exit_code="$(docker inspect -f '{{.State.ExitCode}}' "$turn")"
if [[ "$exit_code" != 0 ]]; then
  echo "coturn exited with code $exit_code after the drain" >&2
  exit 1
fi
docker logs "$turn" >"$fixture/turn.log" 2>&1
if grep -Fq -f "$fixture/shared/shared-secret" "$fixture/turn.log"; then
  echo "coturn logged the trial shared secret" >&2
  exit 1
fi

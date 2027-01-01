#!/usr/bin/env bash
# Install two releases of the chart with the store on in a throwaway kind
# cluster with Cilium, and break the first one's store. See README.md.
set -euo pipefail
cd "$(dirname "$0")/../.."

node_image=${NODE_IMAGE:-kindest/node:v1.35.8}
cilium_version=${CILIUM_VERSION:-1.19.1}
cluster=waddle-store-trial-$RANDOM
node=$cluster-control-plane
work=$(mktemp -d)
# Never the user's kubeconfig: every command here goes to the new cluster.
export KUBECONFIG=$work/kubeconfig
ns=calls

created='' writer=''
finish() {
  status=$?
  [[ -z "$writer" ]] || kill "$writer" 2>/dev/null || true
  if [[ -z "$created" ]]; then
    # kind itself removes a cluster that does not start.
    echo "kind did not create $cluster, so nothing is deleted"
    rm -rf "$work"
  elif [[ "${KEEP:-}" = 1 ]]; then
    echo "kept: kind cluster $cluster, kubeconfig $KUBECONFIG"
  else
    kind delete cluster --name "$cluster"
    rm -rf "$work"
  fi
  exit "$status"
}
trap finish EXIT

k() { kubectl -n "$ns" "$@"; }
say() { echo "[$(date +%H:%M:%S)] $*"; }
now() { python3 -c 'import time; print(time.time())'; }
since() {
  local began=$1
  python3 -c 'import sys, time; print(f"{time.time() - float(sys.argv[1]):.1f} s")' "$began"
}
fail() {
  say "FAILED: $*"
  k get pods -o wide || true
  exit 1
}

# store POD COMMAND...: ask a data pod, with the password it was started with.
store() {
  local pod=$1
  shift
  # shellcheck disable=SC2016 # expands in the pod
  k exec "$pod" -c store -- sh -c 'VALKEYCLI_AUTH=$STORE_PASSWORD timeout 2 valkey-cli "$@"' sh "$@" 2>/dev/null
}
# The data pod that the first sentinel to answer calls the primary.
primary() {
  local i
  for i in 0 1 2; do
    sentinel_says "$i" | grep . && return
  done
  return 1
}
sentinel_says() {
  local number=$1
  # shellcheck disable=SC2016
  k exec "a-store-sentinel-$number" -c sentinel -- sh -c \
    'VALKEYCLI_AUTH=$STORE_SENTINEL_PASSWORD timeout 2 valkey-cli -p 26379 SENTINEL get-master-addr-by-name a' 2>/dev/null |
    sed -n '1s/\..*//p'
}
other() {
  local pod=$1
  if [[ "$pod" = a-store-0 ]]; then echo a-store-1; else echo a-store-0; fi
}
until_primary() {
  local want=$1 deadline=$((SECONDS + 120))
  until [[ "$(primary || true)" = "$want" ]] && [[ "$(store "$want" ROLE | head -1)" = master ]]; do
    [[ $SECONDS -lt $deadline ]] || fail "$want did not become the primary"
    sleep 0.3
  done
}
all_ready() { # [RELEASE]: 5 ready pods, none still stopping, and one primary
  local release=${1:-a} deadline=$((SECONDS + 240))
  until [[ "$(k get pods -l "app.kubernetes.io/instance=$release,app.kubernetes.io/name=livekit-sfu-store" -o json | jq '[.items[]
      | select(.metadata.deletionTimestamp == null and any(.status.conditions[]?; .type == "Ready" and .status == "True"))] | length')" = 5 ]]; do
    [[ $SECONDS -lt $deadline ]] || fail "the store of release $release is not ready"
    sleep 0.5
  done
  k rollout status "statefulset/$release-store" --timeout 180s >/dev/null
  one_primary "$release"
}
one_primary() { # RELEASE: asks the data pods, not the sentinels
  local release=$1 deadline=$((SECONDS + 120))
  until [[ "$(roles "$release" | tr ' ' '\n' | sed 's/.*=//' | sort | paste -sd, -)" = master,slave ]]; do
    [[ $SECONDS -lt $deadline ]] || fail "release $release has no single primary: $(roles "$release")"
    sleep 0.5
  done
}
roles() {
  local release=${1:-a} i
  for i in 0 1; do echo "$release-store-$i=$(store "$release-store-$i" ROLE | head -1)"; done | paste -sd' ' -
}
keep() {
  local value=$1
  [[ "$(store "$(primary)" SET trial:marker "$value")" = OK ]] || fail "the primary refuses writes"
}
kept() {
  local value=$1
  [[ "$(store "$(primary)" GET trial:marker)" = "$value" ]] || fail "the store lost what was written before: $value"
}
# The process of a data pod, from the node.
signal() {
  local name=$1 pod=$2
  docker exec "$node" sh -c "kill -$name \$(crictl inspect \$(crictl ps -q --label io.kubernetes.pod.name=$pod) | jq .info.pid)"
}

say "creating $cluster"
cat >"$work/kind.yaml" <<KIND
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
networking:
  disableDefaultCNI: true
KIND
kind create cluster --name "$cluster" --image "$node_image" --config "$work/kind.yaml" --quiet
created=1
helm install cilium cilium --repo https://helm.cilium.io --version "$cilium_version" -n kube-system \
  --set operator.replicas=1 --set ipam.mode=kubernetes --wait --timeout 10m >/dev/null
kubectl create namespace "$ns" >/dev/null

openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=turn.example -keyout "$work/tls.key" -out "$work/tls.crt" 2>/dev/null
install_release() {
  local release=$1 values=$2
  shift 2
  helm upgrade --install "$release" "${chart:-charts/livekit-sfu}" -n "$ns" -f "cmd/testdata/livekit-sfu/$values.yaml" \
    --set store.enabled=true --set "store.auth.existingSecret=$release-store-auth" "$@" >/dev/null
}
for release in a b; do
  k create secret generic "$release-store-auth" --from-literal "password=$(openssl rand -hex 24)" \
    --from-literal "sentinel-password=$(openssl rand -hex 24)" >/dev/null
  k create secret tls "turn-$release-tls" --cert "$work/tls.crt" --key "$work/tls.key" >/dev/null
done

start=$(now)
# Release a's SFU may leave its own policy, and release b has none. So only the
# policy of release a's store decides what reaches it.
install_release a tenant-a
install_release b tenant-b --set networkPolicy.enabled=false
all_ready
all_ready b
say "both stores ready after $(since "$start"), primary $(primary), $(roles)"
[[ "$(primary)" = a-store-0 ]] || fail "a new store must start with the first pod as primary"
sfu_ready() {
  k rollout status deployment/a --timeout 180s >/dev/null || fail "the SFU is not ready"
  [[ "$(store "$(primary)" HLEN nodes)" = 1 ]] || fail "the SFU is not in its store"
}
# The SFU's pod, its restarts, and since when it is ready.
sfu_state() {
  k get pod -l app.kubernetes.io/name=livekit-sfu,app.kubernetes.io/instance=a -o json | jq -r '.items[]
    | select(.metadata.deletionTimestamp == null)
    | "\(.metadata.name) \(.status.containerStatuses[0].restartCount) \(.status.conditions[] | select(.type == "Ready") | "\(.status) \(.lastTransitionTime)")"'
}
sfu_ready
sfu=$(sfu_state)
say "the SFU of release a is ready and in its store"

say "== network policy"
reach() { # POD_LABELS HOST PORT: open, or closed
  local labels=$1 host=$2 port=$3
  k run "probe-$RANDOM" --rm -i --quiet --restart Never --labels "$labels" --image "$image" --command -- \
    timeout 5 valkey-cli -h "$host" -p "$port" PING 2>&1 | grep NOAUTH >/dev/null && echo open || echo closed
}
image=$(k get pod a-store-0 -o jsonpath='{.spec.containers[0].image}')
expect_reach() { # WHO POD_LABELS HOST PORT open|closed
  local who=$1 labels=$2 host=$3 port=$4 want=$5 got
  got=$(reach "$labels" "$host" "$port")
  say "$who -> $host:$port is $got"
  [[ "$got" = "$want" ]] || fail "expected $want"
}
for port in 6379 26379; do
  host=a-store-0.a-store
  [[ $port = 6379 ]] || host=a-store-sentinel-0.a-store-sentinel
  expect_reach "the recorder of release a" app.kubernetes.io/instance=a,app.kubernetes.io/component=recorder $host $port open
  expect_reach "the recorder of release b" app.kubernetes.io/instance=b,app.kubernetes.io/component=recorder $host $port closed
  expect_reach "an unrelated pod" app=unrelated $host $port closed
done
labels=app.kubernetes.io/name=livekit-sfu,app.kubernetes.io/instance
expect_reach "the SFU of release a" $labels=a a-store-0.a-store 6379 open
expect_reach "the SFU of release b" $labels=b a-store-0.a-store 6379 closed

say "== delete the primary's pod (as an update or a drain does)"
old=$(primary) new=$(other "$(primary)")
keep deleted
address=$(k get pod "$old" -o jsonpath='{.status.podIP}')
start=$(now)
k delete pod "$old" --wait=false >/dev/null
until_primary "$new"
say "$new took over after $(since "$start")"
all_ready
kept deleted
say "$old came back with address $(k get pod "$old" -o jsonpath='{.status.podIP}'), was $address: $(roles)"

say "== hand over, then restart both data pods without sentinels"
old=$(primary) new=$(other "$(primary)")
keep alone
k delete pod "$old" >/dev/null
until_primary "$new"
all_ready
k scale statefulset/a-store-sentinel --replicas 0 >/dev/null
k wait pod -l app.kubernetes.io/instance=a,app.kubernetes.io/component=store-sentinel --for delete --timeout 60s >/dev/null
k delete pod a-store-0 a-store-1 >/dev/null
# The pods ask the sentinels for up to 76 s before they use their last role.
sleep 80
one_primary a
alone=$(roles | tr ' ' '\n' | sed -n 's/=master$//p')
[[ "$alone" = "$new" ]] || fail "$new was the primary, now it is $alone"
[[ "$(store "$alone" GET trial:marker)" = alone ]] || fail "the store lost its data without sentinels"
say "without sentinels: $(roles)"
k scale statefulset/a-store-sentinel --replicas 3 >/dev/null
all_ready
for i in 0 1 2; do
  [[ "$(sentinel_says "$i")" = "$alone" ]] || fail "sentinel $i says $(sentinel_says "$i"), not $alone"
done
kept alone
say "the sentinels are back and agree on $alone: $(roles)"

say "== kill the primary's process"
old=$(primary)
keep killed
start=$(now)
signal KILL "$old"
sleep 10
all_ready
kept killed
say "ready after $(since "$start"), primary was $old, is $(primary): $(roles)"

say "== freeze the primary's process"
old=$(primary) new=$(other "$(primary)")
keep frozen
restarts=$(k get pod "$old" -o jsonpath='{.status.containerStatuses[0].restartCount}')
start=$(now)
signal STOP "$old"
until_primary "$new"
say "$new took over after $(since "$start")"
until [[ "$(k get pod "$old" -o jsonpath='{.status.containerStatuses[0].restartCount}')" -gt "$restarts" ]]; do sleep 0.5; done
say "kubelet restarted the frozen $old after $(since "$start")"
all_ready
kept frozen
say "$(roles)"

# The second pod must be the primary now, or the next checks prove nothing:
# a full restart has to bring back the last primary, not the first pod.
second_is_primary() {
  [[ "$(primary)" = a-store-1 ]] && return
  k delete pod a-store-0 >/dev/null
  until_primary a-store-1
  all_ready
}
second_is_primary

say "== delete all 5 pods at once, 3 times"
for round in 1 2 3; do
  keep "everything $round"
  start=$(now)
  k delete pod -l app.kubernetes.io/instance=a,app.kubernetes.io/name=livekit-sfu-store --wait=false >/dev/null
  sleep 5
  all_ready
  kept "everything $round"
  say "ready after $(since "$start"): $(roles)"
done
second_is_primary

say "== the whole store away for 90 s, longer than the SFU's liveness probe waits"
keep away
k scale statefulset a-store a-store-sentinel --replicas 0 >/dev/null
k wait pod -l app.kubernetes.io/instance=a,app.kubernetes.io/name=livekit-sfu-store --for delete --timeout 120s >/dev/null
sleep 90
[[ "$(sfu_state)" = "$sfu" ]] || fail "the SFU did not stay ready: $sfu, now $(sfu_state)"
k scale statefulset a-store --replicas 2 >/dev/null
k scale statefulset a-store-sentinel --replicas 3 >/dev/null
all_ready
kept away
sleep 10
[[ "$(sfu_state)" = "$sfu" ]] || fail "the SFU did not stay ready: $sfu, now $(sfu_state)"
sfu_ready
say "through all of the above the SFU stayed ready and did not restart"

say "== kill the SFU while the store lists a room"
store "$(primary)" HSET rooms ghost x >/dev/null
store "$(primary)" HSET room_participants:ghost alice x >/dev/null
store "$(primary)" HSET egress recording x >/dev/null
docker exec "$node" sh -c "kill -KILL \$(crictl inspect \$(crictl ps -q --label io.kubernetes.pod.name=${sfu%% *}) | jq .info.pid)"
deadline=$((SECONDS + 180))
until [[ "$(sfu_state)" = "${sfu%% *} 1 True "* ]]; do
  [[ $SECONDS -lt $deadline ]] || fail "the SFU did not restart: $(sfu_state)"
  sleep 1
done
sfu_ready
[[ "$(store "$(primary)" EXISTS rooms room_participants:ghost)" = 0 ]] || fail "the SFU still lists the old room"
[[ "$(store "$(primary)" HLEN egress)" = 1 ]] || fail "the recordings are gone"
store "$(primary)" DEL egress >/dev/null
say "the SFU restarted and forgot the room, and kept the recording"

say "== restart the node"
keep node
start=$(now)
docker restart "$node" >/dev/null
until kubectl get --raw /readyz >/dev/null 2>&1; do sleep 1; done
kubectl -n kube-system rollout status daemonset/cilium --timeout 300s >/dev/null
sleep 15
all_ready
last=$(primary)
kept node
say "ready after $(since "$start"), primary was a-store-1, is $last: $(roles)"

say "== update the store while it is written to"
(
  while [[ ! -e "$work/stop" ]]; do
    for pod in a-store-0 a-store-1; do store "$pod" SET trial:writes "$(now)" || true; done | grep OK >/dev/null || now >>"$work/refused"
  done
) &
writer=$!
keep updated
# To a version that names its probes differently, so that old and new pods need
# their own script.
cp -R charts/livekit-sfu "$work/next"
for file in files/store/store.sh templates/store-statefulset.yaml; do
  sed 's/-live/-alive/' "charts/livekit-sfu/$file" >"$work/next/$file"
done
grep -q 'store-alive)' "$work/next/files/store/store.sh" || fail "the next version renames no probe"
chart=$work/next install_release a tenant-a
all_ready
k rollout status statefulset/a-store-sentinel --timeout 180s >/dev/null
touch "$work/stop"
wait "$writer"
writer=''
kept updated
say "updated, $(cat "$work/refused" 2>/dev/null | wc -l | tr -d ' ') rounds of writes refused: $(roles)"

say "== roll that update back"
keep "rolled back"
helm rollback a -n "$ns" >/dev/null
all_ready
k rollout status statefulset/a-store-sentinel --timeout 180s >/dev/null
kept "rolled back"
say "$(roles)"

say "== change the passwords"
k create secret generic a-store-auth --from-literal "password=$(openssl rand -hex 24)" \
  --from-literal "sentinel-password=$(openssl rand -hex 24)" --dry-run=client -o yaml | k replace -f - >/dev/null
k delete pod -l app.kubernetes.io/instance=a,app.kubernetes.io/name=livekit-sfu-store --wait=false >/dev/null
sleep 5
all_ready
kept "rolled back"
k rollout restart deployment/a >/dev/null
sfu_ready
say "all pods use the new passwords: $(roles)"

say "== turn the store off, and on again"
helm upgrade a charts/livekit-sfu -n "$ns" -f cmd/testdata/livekit-sfu/tenant-a.yaml >/dev/null
k wait pod -l app.kubernetes.io/instance=a,app.kubernetes.io/name=livekit-sfu-store --for delete --timeout 120s >/dev/null
k rollout status deployment/a --timeout 180s >/dev/null || fail "the SFU needs the store that is off"
say "store gone, the SFU runs without it, $(k get pvc -l app.kubernetes.io/instance=a --no-headers | wc -l | tr -d ' ') volumes left"
install_release a tenant-a
sleep 5
all_ready
kept "rolled back"
sfu_ready
say "store back with its data, and the SFU in it: $(roles)"
say PASSED

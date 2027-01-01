#!/bin/sh
# Runs the pods of the SFU's store: a primary and a replica, and 3 sentinels.
#
#   store.sh serve       run a data pod
#   store.sh sentinel    run a sentinel pod
#   store.sh probe ...   health checks, see probe()
#   store.sh step-down   hand the primary role over before the pod stops
#
# A pod's address changes when it is replaced, so every pod is known by its DNS
# name, and the names are resolved again on each reconnect.
set -eu

# Set by the StatefulSets: POD_NAME, POD_NAMESPACE, STORE (the data pods'
# StatefulSet), STORE_PRIMARY_NAME (what sentinels call the primary),
# STORE_PASSWORD and STORE_SENTINEL_PASSWORD.
port=6379
sentinel_port=26379

# A StatefulSet's pods are named after it and share a Service of that name.
host() {
  echo "$1.${1%-*}.$POD_NAMESPACE.svc"
}

# ask HOST PORT PASSWORD COMMAND...
ask() {
  ask_host=$1 ask_port=$2 ask_password=$3
  shift 3
  VALKEYCLI_AUTH=$ask_password timeout 2 valkey-cli -h "$ask_host" -p "$ask_port" "$@" 2>&1
}

ask_sentinel() {
  ask_number=$1
  shift
  ask "$(host "$STORE-sentinel-$ask_number")" "$sentinel_port" "$STORE_SENTINEL_PASSWORD" -e "$@"
}

# The primary's name, if two sentinels agree on it. After a full stop one of
# them can be behind, and the two data pods must not get different answers.
current_primary() {
  for i in 0 1 2; do
    if answer=$(ask_sentinel "$i" SENTINEL get-master-addr-by-name "$STORE_PRIMARY_NAME"); then
      echo "$answer" | sed -n 1p
    fi
  done | sort | uniq -d
}

# The SFU gets the same Secret through its environment, so a value that has to
# be quoted or trimmed here would not match there.
check_password() {
  checked_name=$1 checked_value=$2
  case $checked_value in
    '' | *[!A-Za-z0-9._~+/=-]*)
      echo >&2 "the $checked_name must be letters, digits or ._~+/=- only, without a final newline"
      exit 1
      ;;
    *) ;;
  esac
}

serve() {
  conf=/data/valkey.conf
  me=$(host "$POD_NAME")
  # The sentinels know the primary. Wait for them only if this pod has run
  # before: then its own last role is the fallback, and it can be out of date.
  # Sentinel writes each new role to the pods' files within a second. If it did
  # not get to that, the pods can start as two replicas or two primaries, until
  # the sentinels are back and settle it, with the data kept.
  primary=$(current_primary)
  if [ -z "$primary" ] && [ -f "$conf" ]; then
    for _ in 1 2 3 4 5 6 7 8 9 10; do
      sleep 1
      primary=$(current_primary)
      [ -z "$primary" ] || break
    done
    if [ -z "$primary" ]; then
      primary=$(awk '$1 == "replicaof" { print $2 }' "$conf")
      primary=${primary:-$me}
    fi
  fi
  primary=${primary:-$(host "$STORE-0")}
  {
    cat /etc/store/valkey.conf
    # Flux can drop the final newline of the file.
    echo
    echo "port $port"
    echo "maxmemory $STORE_MAX_MEMORY"
    echo "requirepass $STORE_PASSWORD"
    echo "primaryauth $STORE_PASSWORD"
    echo "replica-announce-ip $me"
    [ "$primary" = "$me" ] || echo "replicaof $primary $port"
  } >"$conf.new"
  mv "$conf.new" "$conf"
  echo "starting $me with primary $primary"
  exec valkey-server "$conf"
}

sentinel() {
  conf=/data/sentinel.conf
  me=$(host "$POD_NAME")
  # Sentinel keeps its state in its own configuration file: its identity, its
  # votes, and who the primary is. Keep that, and set everything else again.
  primary='' state=''
  if [ -f "$conf" ]; then
    primary=$(awk '$1 == "sentinel" && $2 == "monitor" { print $4 }' "$conf")
    state=$(grep -E '^sentinel (myid|current-epoch|config-epoch|leader-epoch|known-replica|known-sentinel) ' "$conf" || true)
  fi
  primary=${primary:-$(current_primary)}
  primary=${primary:-$(host "$STORE-0")}
  # Sentinels that notice a silent primary together each vote for themselves,
  # nobody wins, and the next election is seconds later. Let them notice in turn.
  down_after=$((STORE_DOWN_AFTER_MS + ${POD_NAME##*-} * 500))
  {
    echo "dir /data"
    echo "port $sentinel_port"
    echo "protected-mode no"
    echo "requirepass $STORE_SENTINEL_PASSWORD"
    echo "sentinel sentinel-pass $STORE_SENTINEL_PASSWORD"
    echo "sentinel resolve-hostnames yes"
    echo "sentinel announce-hostnames yes"
    echo "sentinel announce-ip $me"
    echo "sentinel announce-port $sentinel_port"
    echo "sentinel monitor $STORE_PRIMARY_NAME $primary $port 2"
    echo "sentinel auth-pass $STORE_PRIMARY_NAME $STORE_PASSWORD"
    echo "sentinel down-after-milliseconds $STORE_PRIMARY_NAME $down_after"
    echo "sentinel failover-timeout $STORE_PRIMARY_NAME $STORE_FAILOVER_TIMEOUT_MS"
    echo "$state"
  } >"$conf.new"
  mv "$conf.new" "$conf"
  echo "starting $me with primary $primary"
  exec valkey-sentinel "$conf"
}

local_store() {
  ask 127.0.0.1 "$port" "$STORE_PASSWORD" "$@"
}

local_sentinel() {
  ask 127.0.0.1 "$sentinel_port" "$STORE_SENTINEL_PASSWORD" "$@"
}

replication() {
  replication_field=$1
  local_store INFO replication | tr -d '\r' | sed -n "s/^$replication_field://p"
}

probe() {
  probe_name=$1
  case $probe_name in
    # It answers, or it is loading the copy it got from the primary.
    store-live) local_store PING | grep -Eq '^(PONG|LOADING)' ;;
    # It serves its data, and a replica could take over with a current copy.
    store-ready)
      [ "$(local_store PING)" = PONG ]
      [ "$(replication role)" = master ] || [ "$(replication master_link_status)" = up ]
      ;;
    sentinel-live) [ "$(local_sentinel PING)" = PONG ] ;;
    # It sees enough other sentinels to agree on a failover.
    sentinel-ready) local_sentinel SENTINEL ckquorum "$STORE_PRIMARY_NAME" | grep -q '^OK' ;;
    *)
      echo >&2 "unknown probe $probe_name"
      return 2
      ;;
  esac
}

# Coordinated: the replica catches up while writes are paused, so nothing is
# lost. It takes 1 to 3 seconds. If it takes longer, the other pods are
# stopping too, and waiting only delays their start.
step_down() {
  [ "$(replication role)" = master ] || return 0
  for i in 0 1 2; do
    ! ask_sentinel "$i" SENTINEL failover "$STORE_PRIMARY_NAME" coordinated || break
    [ "$i" != 2 ] || return 0
  done
  for _ in 1 2 3 4 5; do
    [ "$(replication role)" != slave ] || return 0
    sleep 1
  done
}

check_password "store password" "$STORE_PASSWORD"
check_password "sentinel password" "$STORE_SENTINEL_PASSWORD"
case $1 in
  serve) serve ;;
  sentinel) sentinel ;;
  probe) probe "$2" ;;
  step-down) step_down ;;
  *)
    echo >&2 "unknown command $1"
    exit 2
    ;;
esac

# Starts an SFU that has a store.
#
# LiveKit keeps its rooms in the store and removes a room when it closes. An SFU
# that was killed leaves its rooms there, and LiveKit goes on listing their
# participants: Waddle would show them in a call for good. This release has one
# SFU, so no room is open while it starts, unless a replaced pod still waits for
# its calls to end: see README.md. Recordings and revoked tokens stay.
#
# The image has no Valkey client. Both data pods get the commands, and only the
# primary can carry them out. Without a primary the SFU cannot start anyway.
set -eu
# This is the container's first process, which ignores SIGTERM by default.
trap 'exit 143' TERM
script="
  for _, name in ipairs({'nodes', 'rooms', 'room_internal', 'room_node_map',
      'room_lock:*', 'room_participants:*', 'agent_dispatch:*', 'agent_job:*'}) do
    for _, key in ipairs(redis.call('KEYS', name)) do redis.call('DEL', key) end
  end
  return 'forgotten'"
forget_rooms() {
  for host in $STORE_HOSTS; do
    printf 'AUTH %s\r\nEVAL "%s" 0\r\nQUIT\r\n' "$LIVEKIT_REDIS_PASSWORD" "$(echo "$script" | tr '\n' ' ')" |
      nc -w 2 "$host" 6379 2>/dev/null || true
  done | grep -q forgotten
}
until forget_rooms; do
  echo "waiting for the store's primary"
  sleep 1
done
exec /livekit-server

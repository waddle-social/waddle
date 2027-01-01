# livekit-sfu chart

This chart installs one LiveKit SFU with its Services, ConfigMap and Cilium
policy. Each release can also install [coturn](#coturn) and an
[SFU store](#store). Both are off by default. See the
`waddle.social/component-versions` annotation in `Chart.yaml` for the shipped
versions. The chart fixes `replicaCount` at 1, so a new SFU pod ends every
call on the release.

The [tenant install guide](../../../../docs/operations/tenant-calls.md#stand-up-a-dedicated-sfu-from-the-chart)
covers the values that each release must set. This file covers the image,
the probes, the rules that future components must follow, and rollback.

## Image

| Value | Default | Meaning |
| --- | --- | --- |
| `image.repository` | `livekit/livekit-server` | Image name. |
| `image.tag` | `v1.14.1@sha256:d5156d09…b3c` | Version tag followed by the digest of its multi-arch index. |
| `image.pullPolicy` | `IfNotPresent` | Kubelet pull policy. |

The container image is `<repository>:<tag>`, for example
`livekit/livekit-server:v1.14.1@sha256:…`. When a reference has a digest,
the runtime pulls by the digest and ignores the tag. The tag stays in the
reference so that a person can read the version. The chart rejects an
`image.tag` that is not a version tag followed by `@sha256:` and 64 hex
digits. That rule covers overrides too: a release cannot run an image that
is identified only by its tag.

The digest goes in `image.tag` rather than in a separate key. Renovate reads
the adjacent `repository` and `tag` lines of `values.yaml` and
`gitops/livekit-sfu/helmrelease.yaml` and updates the version and the digest
together. A separate digest key would keep the old digest after a tag bump,
and the pod would keep running the old image.

### Bump the SFU image

Renovate opens these pull requests itself (see the
[LiveKit release policy](../../docs/livekit-versions.md)). To bump by hand,
from `infrastructure/waddle.cloud`:

1. Resolve the digest of the index, not of a single-platform manifest:

   ```sh
   crane digest livekit/livekit-server:v1.13.12
   # or: skopeo inspect --raw docker://docker.io/livekit/livekit-server:v1.13.12 | shasum -a 256
   ```

2. Set the same `tag: v1.13.12@sha256:<digest>` in `charts/livekit-sfu/values.yaml`
   and in `spec.values.image` of `gitops/livekit-sfu/helmrelease.yaml`.
3. From the repository root, run `bun scripts/sync-livekit-chart.ts`. It
   sets `appVersion` and the `sfu` entry of `waddle.social/component-versions`
   to the tag without the digest, and bumps the chart's patch version.
4. Back in `infrastructure/waddle.cloud`, run
   `bash scripts/check_livekit_chart.sh` and the config gate in
   [livekit-upgrade-1.13.md](../../docs/livekit-upgrade-1.13.md#config-gate-evidence-2026-12-08)
   against the new image.

`TestLivekitProductionChartAndImageVersionsAgree` fails if the tag in the
defaults and the tag in the production release differ, if either has no
digest, or if `appVersion` is not the tag without its digest.

Merging an image change in `helmrelease.yaml` replaces the production pod,
including when the chart pin stays the same. Merge it in a window with no
calls.

## Probes

All three probes send `GET /` to the `http` port (`livekit.port`, 7880). With
the [store](#the-sfu-and-its-store) on, readiness and liveness ask elsewhere.
livekit-server v1.13.11 does not have a separate health endpoint. `/` returns 200
while the node-stats loop, which runs every 2 s, has run within the last 4 s.
Otherwise it returns 406. While the process is still starting, nothing listens on
the port, so the connection is refused. The chart's network policy already
admits kubelet on this port.

| Value | Default | Effect |
| --- | --- | --- |
| `probes.startup.periodSeconds` | 5 | |
| `probes.startup.timeoutSeconds` | 3 | |
| `probes.startup.failureThreshold` | 36 | The container has at least 175 s to answer before kubelet restarts it (35 periods after the first probe). |
| `probes.startup.terminationGracePeriodSeconds` | 30 | A startup kill waits at most 30 s. |
| `probes.readiness.periodSeconds` | 5 | |
| `probes.readiness.timeoutSeconds` | 3 | |
| `probes.readiness.failureThreshold` | 2 | At most 13 s after the pod stops answering, it leaves the endpoints of every Service that selects the SFU. |
| `probes.readiness.successThreshold` | 1 | One answer returns it. |
| `probes.liveness.periodSeconds` | 10 | |
| `probes.liveness.timeoutSeconds` | 5 | |
| `probes.liveness.failureThreshold` | 7 | Kubelet restarts the container only after 7 misses, at least 60 s from the first miss. |
| `probes.liveness.terminationGracePeriodSeconds` | 60 | A liveness kill waits at most 60 s. |

Each map is copied into its probe after the `httpGet` handler, so other
timing fields of a
[probe](https://kubernetes.io/docs/reference/kubernetes-api/workload-resources/pod-v1/#Probe),
such as `initialDelaySeconds`, can be set as well. The chart refuses a
missing or empty probe map, a handler key (`httpGet`, `exec`, `tcpSocket`,
`grpc`) and `terminationGracePeriodSeconds` on the readiness probe, which
Kubernetes accepts only on startup and liveness probes.

### Startup: the budget

With `rtc.use_external_ip: true`, livekit-server v1.13.11 resolves its
public address while it validates its configuration, before it opens any
listener
([`determineIP`](https://github.com/livekit/mediatransportutil/blob/dd8e31a0adc0/pkg/rtcconfig/ip.go#L35-L60),
called from
[`RTC.Validate`](https://github.com/livekit/livekit/blob/v1.13.11/pkg/config/config.go#L718)):

- It makes 3 attempts. Each attempt asks the 3 default STUN servers in turn
  and waits up to 5 s for each answer, under a deadline of 30 s per attempt
  (3 × (5 s ping + 5 s validation)). It pauses 0.5 s after each failure. The
  bound is 3 × 30 s + 1.5 s = 91.5 s. When the servers simply do not answer,
  the attempts take 3 × 3 × 5 s + 1.5 s = 46.5 s.
- `NewWebRTCConfig` then maps each local address to its external address.
  A 5 s timer caps this step. The first answer resets the timer to 1 s, so
  the step takes at most 6 s.
- The first node-stats update that makes `/` return 200 runs 2 s after the
  router starts.

The worst case is 99.5 s, so the chart allows 175 s or more. The extra time covers
a CPU-starved start and slow DNS. Lookups for the STUN host names are not
bound by the deadline. Before this change the pod had no startup probe.
The default liveness timing (3 × 10 s) killed a pod after 30 s, while
discovery could still succeed. `cmd/livekit_probes_test.go` requires a
startup budget of at least 100 s.

Observed on 2026-12-15 with the production config, the digest-pinned
linux/amd64 image and Docker on arm64:

- When STUN answered, `/` returned 200 after 9 s. This included the 5 s
  mapping timer, because Docker NAT failed the external-address check.
- When every STUN answer was dropped, livekit-server exited by itself
  after 48 s with `could not resolve external IP: context deadline
  exceeded`.

Without STUN the process exits by itself, and no probe setting changes
that. The startup budget only keeps kubelet from killing a start that would
have succeeded. Keep `probes.startup` below the timeout of the Helm upgrade
(the Flux default is 5 minutes). Otherwise Flux would roll back a start that
is slow but healthy. `cmd/livekit_probes_test.go` counts a budget as
`initialDelaySeconds + periodSeconds × (failureThreshold − 1)`: kubelet acts
on the probe that reaches the threshold.

### Readiness: leave the Services quickly

With embedded TURN, readiness controls the endpoints of every Service of the
release, including the RTC and TURN NodePorts, not only signalling. With
coturn enabled, the TURN Services follow coturn's readiness probe.

Two misses 5 s apart remove the pod 5 to 13 s after it goes silent. `/` fails
only once the 2 s stats loop has not run for more than 4 s, and two misses
are needed, so a garbage-collection pause or a short CPU burst does not
trip it.

### Liveness: restart only a dead process

A restart ends every call on the single pod, so liveness waits for seven
misses 10 s apart, each allowed 5 s: at least 60 s from the first miss to
the restart. A process that has not answered for a minute is no longer
carrying calls. On SIGTERM, livekit-server waits for
every participant to leave
([`Stop`](https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/server.go#L375-L399)).
The pod allows that for `terminationGracePeriodSeconds: 18000`. A process
that stopped answering cannot drain, so the liveness and startup probes set
their own short grace period. Without one, a liveness kill could wait five
hours.

## Coturn

Set `coturn.enabled: true` to run one coturn pod for the release. The SFU
turns off embedded TURN and advertises coturn over UDP and TLS. The existing
`<release>-turn-udp` and `<release>-turn` Services select coturn. Route the
TCP Service port `coturn.tlsPort` through Gateway TLS passthrough and point
`coturn.host` at the TLS listener and the UDP NodePort. The Service targets
the named `turn-tls` port, which maps to the unprivileged `coturn.tlsContainerPort`.
Give each release
its own hostname, NodePort and Secrets. The UDP Service reuses the
annotations and traffic policy from `nodePorts.turnUdp`.

| Value | Default | Meaning |
| --- | --- | --- |
| `coturn.host`, `coturn.tlsPort` | required | Public TURN hostname and TLS port. The certificate must cover the hostname. |
| `coturn.tlsContainerPort` | `5349` | In-pod TLS listener. |
| `coturn.udpPort`, `coturn.nodePort` | required | UDP listener and public NodePort. Set both to the same port. |
| `coturn.peerIP` | required | Exact IPv4 address of this SFU's advertised UDP media candidate. |
| `coturn.ttlSeconds` | required | Lifetime of LiveKit's TURN credentials. Match the tenant's `turnTtlSeconds`. |
| `coturn.auth.existingSecret`, `coturn.auth.secretKey` | required Secret name, `shared-secret` | Secret and key holding the TURN REST shared secret. |
| `turn.secretName`, `turn.certKey`, `turn.keyKey` | required Secret name, `tls.crt`, `tls.key` | TLS certificate chain and key. |
| `coturn.relayPortMin`, `coturn.relayPortMax` | `49152`, `57343` | Inclusive in-pod UDP allocation port range. |
| `coturn.userQuota` | `16` | Maximum allocations per TURN user. |
| `coturn.nodeSelector`, `coturn.tolerations` | `{}`, `[]` | Placement of the coturn pod. |
| `coturn.securityContext.runAsUser`, `coturn.securityContext.runAsGroup`, `coturn.podSecurityContext.fsGroup` | `65534` | Coturn's process and volume identity. |
| `coturn.terminationGracePeriodSeconds` | `14400` | Maximum time for shutdown. |
| `coturn.image.repository`, `coturn.image.tag` | `coturn/coturn`, `4.19.2@sha256:…` | Image pinned by its multi-arch index digest. |

Both pods read the same Kubernetes Secret. LiveKit uses `secret_file` on
each entry in `rtc.turn_servers`. Coturn writes its `static-auth-secret` to
a private runtime file on a memory-backed volume. Use a nonempty secret
with letters, digits or `._~+/=-` and omit the trailing newline. Each
tenant's Waddle server must use the same secret, host, ports and lifetime.
See [Stand up a dedicated SFU from the chart](../../../../docs/operations/tenant-calls.md#stand-up-a-dedicated-sfu-from-the-chart).

For example, create the auth Secret from the same file used by Waddle.

```sh
kubectl -n livekit create secret generic tenant-a-turn-auth \
  --from-file=shared-secret=/secure/path/tenant-a-turn-secret
```

Coturn requires an IPv4 pod address, Cilium policy, `podHostNetwork: false`
and a single `livekit.rtc.udp_port`. Leave `networkPolicy.enabled` on.
The SFU advertises the address of the node it runs on. On a multi-node cluster,
set the SFU's top-level `nodeSelector` to keep it on the node whose advertised
address matches the fixed `coturn.peerIP`. If the SFU advertises a different
address, relayed calls fail while both pods are ready. If you set
`livekit.rtc.use_external_ip: false`, set `livekit.rtc.node_ip` to the same
address as `coturn.peerIP`.

Coturn advertises its pod IP for UDP allocations and accepts the configured
SFU IPv4 address as its relay peer. Cilium allows egress to the release's SFU
on its UDP media port. With the RTC NodePort enabled, Cilium also allows node
identities on that port for the NodePort path. The SFU policy allows the
release's coturn pods and relay port range. Clients send and receive relayed
data over their TURN connection to the listener. Relay peers are limited to
IPv4 unicast and UDP.

The chart sets the total allocation quota to the number of ports in the range.
Four allocations per participant during ICE gathering put 100 ports at about
25 participants. The default gives 8192 ports. A user quota of 16 leaves room
for two peer connections, two client transports, and overlapping allocations
during a restart. At 8192 idle TURN/TLS allocations with permissions and
channels, coturn peaked at about 671 MiB in the Docker capacity check. The
1 GiB memory limit leaves room for queued media and traffic bursts.

Coturn uses the release's `imagePullSecrets` and runs as a non-root user with
a read-only root filesystem. The pinned `turnserver` binary has a file
capability for `NET_BIND_SERVICE`. The container retains it so Linux can
execute the binary. Both listeners use unprivileged ports.

### Coturn probes

Timings are set in `coturn.probes`.

| Probe | Check | Default timing |
| --- | --- | --- |
| Startup | UDP Binding response and a TLS handshake | 24 misses, 5 s apart, with a 4 s timeout |
| Readiness | TLS handshake | 2 misses, 5 s apart, with a 4 s timeout |
| Liveness | UDP Binding response from coturn | 7 misses, 10 s apart, with a 3 s timeout |

Startup allows time for both listeners to come up. Readiness checks that the
TLS listener completes a handshake. Certificate trust and expiry do not affect
pod readiness or remove the UDP endpoint. TURN/TLS clients still verify the
certificate. Liveness checks that coturn can answer a local UDP Binding
request and tolerates brief stalls. Startup and liveness each give a probe
kill 10 s, independent of the four-hour drain.

Coturn checks the mounted TLS certificate every 60 seconds
(`COTURN_CERT_POLL_SECONDS`) and reloads a renewed certificate and its key
with SIGUSR2 while active allocations continue.

### Drain and trial

On pod termination, `preStop` sends SIGUSR1 and waits for coturn to exit.
Coturn stops admitting new allocations while active allocations can continue
on the process. `coturn.terminationGracePeriodSeconds` bounds how long
Kubernetes waits. Continued traffic to an allocation during Kubernetes
Service endpoint replacement is unproven. Schedule changes to the SFU
config, TURN routes or Secrets in a maintenance window. For a shared secret
rotation, update the Secret, restart both the SFU and coturn so they read it,
and update the tenant's copy to match. Verify both Services after a rollout.

From `infrastructure/waddle.cloud`, run `bash scripts/coturn-trial/trial.sh`.
The isolated Docker trial checks authenticated two-way relay and allocation
with peer permission over UDP and TLS. It also checks rejected credentials
and peers, TLS certificate verification, and active allocations during
certificate renewal and drain.

### Check a deployed release

Use `--allocate-only` to check authentication, Allocate and CreatePermission
over UDP or TLS. Set `--peer` to the SFU's advertised UDP IP and port. The
command reports that relayed media was not checked.

Run this from `infrastructure/waddle.cloud` with OpenSSL 4.0 or newer and
the release's shared secret file. OpenSSL reads the key from the file.

```bash
(
  set -euo pipefail
  secret_file=/secure/path/tenant-a-turn-secret
  TURN_USERNAME="$(( $(date +%s) + 60 )):turn-check"
  TURN_PASSWORD="$(printf '%s' "$TURN_USERNAME" |
    openssl mac -digest SHA1 -macopt "keyfile:$secret_file" -binary HMAC |
    openssl base64 -A)"
  export TURN_USERNAME TURN_PASSWORD
  bash scripts/verify-turn-udp-relay.sh --allocate-only --transport tls \
    --addr turn.a.example:443 --peer 192.0.2.17:30884
)
```

For UDP, use `--transport udp` and the release's advertised UDP port. For
TLS with a private CA, pass `--ca /path/to/ca.pem`.

For a tenant rollout, verify SFU-to-relay connectivity and TURN from a
restricted network on web and Android.

## Store

`store.enabled: true` adds a store for this release: [Valkey](https://valkey.io)
as a primary and a replica, watched by 3 sentinels that promote the replica
when the primary is gone. The SFU keeps its rooms and its message bus in it,
and the recorder (#1564) will get its jobs through it.

- **Turning it on or off replaces the SFU pod**, which ends every call. An SFU
  whose store is on does not start without it.
- **It protects against a store restart, not the loss of a node.** The cluster
  has one node until #2100, and the store's pods all run on it.
- **Each SFU has its own.** Never point a second SFU, or anything else, at it.
  LiveKit's message bus ignores database numbers, so two SFUs on one store
  would become one.

The choice of Valkey, and what a failover does to a live call, were
[measured](../../../../docs/research/livekit-store-trial.md).

### Turn it on

Create a Secret in the release's namespace with two different passwords. Use
letters, digits and `._~+/=-` only, without a final newline: the pods refuse
to start with anything else, because the SFU reads the same Secret.

```sh
kubectl -n livekit create secret generic tenant-a-store-auth \
  --from-literal password="$(openssl rand -hex 32)" \
  --from-literal sentinel-password="$(openssl rand -hex 32)"
```

```yaml
store:
  enabled: true
  auth:
    existingSecret: tenant-a-store-auth
```

| Value | Default | Meaning |
| --- | --- | --- |
| `store.image.repository`, `store.image.tag` | `valkey/valkey`, `9.2.2@sha256:…` | Pinned [like the SFU's image](#image). |
| `store.auth.existingSecret` | none, required | Secret with both passwords. |
| `store.auth.passwordKey`, `store.auth.sentinelPasswordKey` | `password`, `sentinel-password` | Its keys. |
| `store.persistence.size`, `store.persistence.storageClassName` | `1Gi`, the cluster's default | One volume for each of the 5 pods. Keep them once the store runs: Kubernetes refuses to change them, and the whole upgrade of the release fails. See [Resize the volumes](#resize-the-volumes). |
| `store.maxMemory` | `128mb` | In `kb`, `mb` or `gb`. The store refuses writes above it. At most half of `store.resources.limits.memory`. |
| `store.sentinel.downAfterMilliseconds` | 5000 | Silence before the primary is replaced. |
| `store.sentinel.failoverTimeoutMilliseconds` | 5000 | A failed election is repeated after twice this. |
| `store.resources`, `store.sentinel.resources` | see `values.yaml` | For each data pod and each sentinel. |
| `store.nodeSelector`, `store.tolerations` | none | For all 5 pods. |

The release name can have at most 37 characters with the store on.

### The SFU and its store

With `store.enabled`, the chart puts the store's `redis` block in the SFU's
configuration, its passwords in the environment, and opens the SFU's network
policy to the store. Three things are different from an SFU without a store:

- **Calls go on for 90 s without the store, new joins do not.** Media never
  passes through it. Joins do, and so does every signal message of a running
  call, such as a new screen share: those wait. By default LiveKit closes the
  connection of a participant after 7.5 s of that. Waddle's web client then
  reconnects, and after 50 s without the store it lost its video for 27 s. So the
  chart sets `livekit.signal_relay.retry_timeout` to `90s`, with which the same
  client did not notice 60 s without the store.
- **Readiness and liveness ask `GET /metrics`** on the `prometheus` port. `/`
  answers 200 only while the SFU gets its own pings back through the store: it
  failed for 7 s in a failover, and for as long as the store was stopped
  (measured on 2027-01-01 with v1.14.1). Readiness would then take the pod out of
  the Services that carry the media, and liveness would end every call after a
  minute. `/metrics` shows that the process answers, not that the store does.
  Startup still asks `/`. So `livekit.prometheus.port` is required, without a
  user name.
- **The SFU forgets old rooms when it starts** (`files/sfu/start.sh`). LiveKit
  deletes a room from the store when it closes, but an SFU that is killed
  cannot. Its rooms would stay listed with everyone who was in them, and Waddle
  would show them in a call for good. The SFU waits for a primary that can
  delete them. Recordings and revoked tokens are kept. This is only right with
  one SFU for each store, so #1536 has to replace it.

**Replace the SFU pod only when no call is running.** A replaced pod waits up to 5
hours for its calls to end, next to the new one, on the same store. If someone
joins the same call on the new pod, the old pod deletes that call's entries when
its own side ends, and Waddle removes the people who are in it.

**After more than about 30 s without the store, people can stay listed.** The SFU
tries only for a while to remove someone who leaves. In a test of 60 s, one
participant stayed listed until their call ended. After a failover, and after
25 to 30 s without the store, nobody did. If Waddle shows someone in a call who
is not there, restart the SFU when no call is running.

When the primary hangs or its node disappears, the SFU's connections for
messages wait for it without a time limit, even after the replica is promoted.
On one node, the store's liveness probe ends that within 25 s. More nodes
(#2100) need something for a node that disappears.

### Connect to it

The ConfigMap `<release>-store-connection` has what a client in the cluster
needs: `redis.yaml`, the `redis` block of a LiveKit configuration without its
passwords, and the Secret's name and keys. In the chart the same block is
`include "livekit-sfu.store.redis" .`. A client needs **both** passwords. With
only the first one, LiveKit does not start: `NOAUTH Authentication required`.
The SFU reads them from `LIVEKIT_REDIS_PASSWORD` and
`LIVEKIT_REDIS_SENTINEL_PASSWORD`, so they can stay out of its ConfigMap. The
recorder has no such variables and takes them in its configuration.

The policy `<release>-store-policy` admits this release's SFU and recorder
(the pods with the labels `app.kubernetes.io/instance: <release>` and
`app.kubernetes.io/component: recorder`) to the data pods on 6379 and the
sentinels on 26379, and the store's pods to each other. Traffic to the store is
not encrypted.

### How it behaves

`files/store/store.sh` runs the pods. The reasons for its choices:

- **Addresses.** A replaced pod has a new address, so the pods announce and
  look up DNS names, such as
  `tenant-a-store-0.tenant-a-store.livekit.svc`. The names are in DNS before
  the pods are ready, because the pods need each other to become ready.
- **What is kept.** Each pod has a volume. The data pods keep the data in an
  append-only file, written to disk every second. The sentinels keep their
  identity, their votes and who the primary is. Without a volume a primary
  that restarted quickly would come back empty, and the replica would copy
  that.
- **Who is primary after a restart.** A data pod asks the sentinels and
  follows what two of them agree on. After 10 tries it takes its own last
  role. The first pod is the primary only of a new store.
- **Scripts.** A change of `files/store` gets a ConfigMap with a new name, so
  pods that wait for their turn in an update or a rollback keep the script that
  their probes call. Helm has removed their ConfigMap by then. They run on, with
  `FailedMount` warnings until they are replaced.
- **Planned stops.** Before a primary stops, it hands over to the replica,
  which catches up first. An update of the store replaces one pod at a time
  and waits for the replica to be in sync.
- **Split brain.** Two of the 3 sentinels must agree before one promotes the
  replica. An old primary that was only cut off accepts writes until it is
  reachable again. The sentinels then make it a replica, which takes about 10
  seconds, and those writes are lost. `min-replicas-to-write 1` would prevent
  this, and is off on purpose: with one replica, the store would refuse every
  write after a failover, until the old primary is back.
- **Elections.** Sentinels that notice a silent primary at the same moment can
  split the vote, and the store then waits another 10 seconds. So the second
  and third sentinel wait 0.5 and 1 second longer than `downAfterMilliseconds`.

### Store probes

The probes run `valkey-cli` in the pod with timings from `store.probes`, the
same for data pods and sentinels.

| Probe | Data pod | Sentinel | Timing |
| --- | --- | --- | --- |
| startup | answers `PING` | answers `PING` | 145 s or more. A pod can ask three sentinels that do not answer for 2 s each, 11 times, a second apart (76 s), and then loads at most `maxMemory`. |
| readiness | answers `PING`, and is the primary or a replica in sync | `SENTINEL ckquorum`: it sees enough sentinels for an election | 2 misses, 5 s apart |
| liveness | answers `PING`, or is loading its data | answers `PING` | 4 misses, 5 s apart, then killed after 3 s |

Liveness is faster than the SFU's. A store restart ends no call, but a frozen
primary does harm until it is killed: the SFU keeps its connections to it,
even after the replica is promoted, and new joins fail for all that time.

### Change the passwords

The pods read the Secret when they start, and pods with different passwords
cannot reach each other. So change the Secret, then replace the 5 pods
together, and restart the store's clients, in a window with no calls. A rolling
restart would stop at the first pod.

```sh
kubectl -n livekit delete pod -l app.kubernetes.io/instance=tenant-a,app.kubernetes.io/name=livekit-sfu-store
```

### Resize the volumes

Kubernetes does not let a StatefulSet change its volumes. Replace the store, in
a window with no calls: [turn it off](#the-store) and delete its volumes, then
turn it on with the new size. The new store starts empty.

## Rules for future components

The recorder (#1564) and the captioning worker (#1524) must follow these
rules when they are added.

- Each one is turned on with its own `<component>.enabled` value.
- Its image is in `<component>.image` with adjacent `repository` and `tag`
  keys. The tag is a version followed by `@sha256:<index digest>`. The
  validation in `validations.yaml` must also cover the component, and the
  component goes in the `waddle.social/component-versions` annotation.
- It has distinct startup, readiness and liveness probes on its own health
  endpoint, with timings under `<component>.probes` and the reasoning
  recorded here. Use the component's real health signal, such as a coturn
  status listener or a store `PING`, and not just an open port.
- Startup is sized to the component's own worst case. Liveness is
  conservative wherever a restart ends calls or recordings. A probe kill
  has a short `terminationGracePeriodSeconds` if the pod drains for a long
  time.
- Render tests in `cmd/livekit_*_test.go` assert the probes and the digest,
  as `cmd/livekit_probes_test.go` does for the SFU.
- Rollback for the component is added below.

## Rollback

You can roll back three things: the chart version, the image, and the values.
Published chart versions never change, so a chart rollback selects an
earlier version. It does not republish one.

Effect on live calls: any rollback that changes the pod template replaces
the only pod. That includes the image, the probes, the environment, and the
rendered `config.yaml` through `checksum/config`. Treat such a rollback as
ending every call and do it in a window with no calls. The old pod gets
SIGTERM and waits for its participants for up to 18000 s. Whether existing
media still reaches a pod that is terminating depends on the Service load
balancer, and nobody has verified it. Changes to the Services or the
network policy alone do not replace the pod, but they can cut media. Nothing
needs to migrate back: what the SFU keeps in the store is only about its
running calls.

### The shared release, managed by Flux

`gitops/livekit-sfu/helmrelease.yaml` describes the production release,
`livekit-sfu` in namespace `livekit`. It ships in the `gitops-livekit-sfu`
artifact. If an upgrade fails, Flux rolls it back by itself
(`upgrade.remediation`: one retry, then `rollback`). For any other
rollback, use Git:

1. Prefer `git revert` of the commit that caused the problem. It restores
   the chart defaults, `Chart.yaml`, the production values and the tests
   together, and `helmPush` publishes nothing for a chart version whose
   content is unchanged. When you edit by hand instead, keep the repository
   checks passing:
   - chart: set `spec.chart.spec.version` to the earlier published version,
     and update the selector guard in `cmd/livekit_upgrade_test.go`
     (`TestLivekitProductionChartAndImageVersionsAgree`) in the same change;
   - image: the tests require the same `tag@sha256:digest` in
     `values.yaml` and `helmrelease.yaml`, so restore it in both and run
     `bun scripts/sync-livekit-chart.ts` from the repository root, which
     sets `appVersion` and bumps the chart's patch version;
   - values: restore the earlier `spec.values`.
2. Merge in a window with no calls. On `main`, `gitopsPush` publishes the
   artifact and a root bundle that pins it by digest. How the artifact reaches
   the cluster depends on whether the `bootstrap` Kustomization, which applies
   the root bundle, is suspended. It has been since April 2026 (#2961):

   ```sh
   kubectl -n flux-system get kustomization bootstrap -o jsonpath='{.spec.suspend}{"\n"}'
   ```

   - **Suspended (`true`):** the pin is not applied. The `livekit-sfu` source
     follows `latest`, and Flux fetches the artifact within 5 minutes (the
     OCIRepository interval).
   - **Not suspended:** Flux fetches the root bundle within 5 minutes and then
     the SFU bundle it names. If the SFU, or anything else the root bundle
     manages, is unhealthy, this can take up to 20 minutes longer; see
     [When the digest does not change](#when-the-digest-does-not-change).

   To apply it sooner:

   ```sh
   # Suspended:
   flux reconcile source oci livekit-sfu -n flux-system
   # Not suspended:
   flux reconcile source oci bootstrap -n flux-system

   # Wait until this names the digest at the end of the gitopsPush log.
   kubectl -n flux-system get ocirepository livekit-sfu \
     -o jsonpath='{.status.artifact.revision}{"\n"}'
   flux reconcile kustomization infra-livekit-sfu -n flux-system
   flux reconcile helmrelease livekit-sfu -n livekit --with-source
   ```

3. Check the result:

   ```sh
   flux get helmreleases -n livekit
   helm history livekit-sfu -n livekit
   kubectl -n livekit get deploy livekit-sfu \
     -o jsonpath='{.spec.template.spec.containers[0].image}{"\n"}'
   kubectl -n livekit rollout status deploy/livekit-sfu
   ```

If you cannot wait for a merge, suspend Flux first. Drift detection is on,
so Flux would undo a manual change on its next reconciliation. Then roll
back with Helm:

```sh
flux suspend kustomization infra-livekit-sfu -n flux-system
flux suspend helmrelease livekit-sfu -n livekit
helm history livekit-sfu -n livekit
helm rollback livekit-sfu <REVISION> -n livekit --wait --timeout 10m
```

Put the same state in Git and wait for `gitopsPush` to publish it. Then let
the Kustomization apply the reverted HelmRelease before helm-controller acts
again:

```sh
# Fetch the reverted artifact now. Use `bootstrap` instead of `livekit-sfu`
# when the bootstrap Kustomization is not suspended (step 2 above).
flux reconcile source oci livekit-sfu -n flux-system
# Wait until this names the digest at the end of the gitopsPush log.
kubectl -n flux-system get ocirepository livekit-sfu \
  -o jsonpath='{.status.artifact.revision}{"\n"}'
# Not `flux resume kustomization`: it waits for the Kustomization to become
# ready, which needs the HelmRelease that is still suspended.
kubectl -n flux-system patch kustomization infra-livekit-sfu \
  --type=merge -p '{"spec":{"suspend":false}}'
```

Check that the live HelmRelease now carries the reverted chart version and
image, and only then resume it:

```sh
kubectl -n livekit get helmrelease livekit-sfu \
  -o jsonpath='{.spec.chart.spec.version} {.spec.values.image.tag}{"\n"}'
flux resume helmrelease livekit-sfu -n livekit
flux get kustomization infra-livekit-sfu -n flux-system
```

Resuming the HelmRelease while it still holds the old spec would upgrade the
release back to the failed state. The Kustomization reports ready only after
the HelmRelease has reconciled.

#### When the digest does not change

Only for a `bootstrap` Kustomization that is not suspended. While it is
suspended, do not set a digest by hand: nothing would move it on, and later
SFU changes would not reach the cluster.

The `bootstrap` Kustomization waits up to 20 minutes for everything it manages
to become healthy, and applies no newer root bundle meanwhile. A failed SFU
upgrade can start such a wait, and suspending `infra-livekit-sfu` does not end
it. To go ahead without it, set the digest yourself, from the last line of the
`gitopsPush` log of the rollback commit:

```sh
# The root bundle must already be the one that names this digest, or the next
# reconciliation puts the old digest back.
flux reconcile source oci bootstrap -n flux-system
kubectl -n flux-system patch ocirepository livekit-sfu \
  --type=merge -p '{"spec":{"ref":{"digest":"sha256:<DIGEST>"}}}'
```

The root bundle applies the same digest when its wait is over. This path is
derived from the Flux settings and has not been tried on the cluster.

### Roll back coturn

Use a maintenance window. Let existing TURN allocations finish before
switching the Services. Then restore the previous release values, including
the embedded TURN settings if the previous release used them, or roll back
to the earlier Helm revision. Turning coturn off replaces the SFU pod and
returns the TURN Services to embedded TURN when it is enabled. Keep the
Secrets until the terminating pods have finished. Update the tenant's TURN
settings to match its active coturn endpoint before enabling calls.

### The store

Each of these replaces the SFU pod, so use a window with no calls.

- **Take the SFU off the store, and keep the store:** go back to chart 0.7.1.
  The SFU then keeps its rooms in memory again. This is the quickest way out if
  calls fail because of the store.
- **Turn it off:** set `store.enabled: false`, which also takes the SFU off it.
  Going back to a chart version before 0.6.0 does the same. The volumes stay in
  both cases, and a store that is turned on again continues with the old data.
  Delete them if it should not:

  ```sh
  kubectl -n livekit delete pvc -l app.kubernetes.io/instance=tenant-a,app.kubernetes.io/name=livekit-sfu-store
  ```

- **Go back to an earlier image:** restore `store.image.tag`. An earlier Valkey
  may refuse data files written by a later one. Then turn the store off, delete
  the volumes as above, and turn it on again: it starts empty.

### A release installed by hand for a tenant

For a release installed with `helm upgrade --install` (for example
`tenant-a`, as in the tenant install guide), keep its values file under
version control:

```sh
helm history tenant-a -n livekit
# Return to an earlier revision: chart version, image and values together.
helm rollback tenant-a <REVISION> -n livekit --wait --timeout 10m
# Or move one thing: restore the earlier image.tag (with its digest) or
# values in tenant-a-values.yaml, and give the chart version explicitly.
helm upgrade tenant-a oci://ghcr.io/waddle-social/waddle/charts/livekit-sfu \
  --version <CHART_VERSION> -n livekit -f tenant-a-values.yaml --wait --timeout 10m
```

Chart versions before 0.5.0 have no `probes` values and do not check the
digest. They ignore the `probes` keys, and they still use a
`tag@sha256:digest` as the image reference.

For the LiveKit v1.11 to v1.13 upgrade specifically, the steps are in
[livekit-upgrade-1.13.md](../../docs/livekit-upgrade-1.13.md#rollback).

## Strict configuration

The container starts without `--disable-strict-config`. #3562 removed the
flag, and `TestLivekitPrometheusConfigAndPortsAgree` keeps it out. Use the
config gate in
[livekit-upgrade-1.13.md](../../docs/livekit-upgrade-1.13.md#config-gate-evidence-2026-12-08)
to check the rendered production config against a new image.

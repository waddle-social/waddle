# LiveKit companion services for a dedicated SFU

Researched 2026-12-06 from upstream primary sources. Marks: **[V]** verified in the cited doc or source file; **[I]** inferred from the cited source, not stated upstream.

## Question

A tenant with its own SFU gets the full companion set. What is the smallest set that makes recording (Egress) and self-hosted captions (an Agents speech-to-text worker) work with one dedicated `livekit-server`? Which parts can be shared across SFUs or tenants?

## Versions read

| Component | Latest release on 2026-12-06 | Source read at |
|---|---|---|
| livekit-server | v1.13.11 (2026-10-25) | tag `v1.13.11` (commit `385aa40`). Waddle pins v1.11.0. The Redis keys and the "redis required" errors cited below are the same at `v1.11.0`. |
| Egress | v1.15.0 (2026-10-06) | tag `v1.15.0` (commit `2edcf71`) |
| Agents (Python) | `livekit-agents@1.9.1` (2026-12-02) | that tag (commit `62929fc`) |
| protocol / psrpc | as pinned by server v1.13.11 | protocol `46332a0`, psrpc `v0.8.2` |
| livekit-helm | no releases | `master` at `9772f75` (2026-10-27). Its charts trail upstream: `egress` 1.14.1, `livekit-server` 1.11.0. |

Release metadata comes from `gh api repos/livekit/{livekit,egress,agents}/releases/latest`.

## Short answer

**Minimum set for one dedicated SFU:** its own `livekit-server`, its own **Redis** (single instance or Sentinel), its own **Egress** deployment plus a storage target, and its own **Agents STT worker** pool plus a self-hosted STT engine. The SFU already has TURN in Waddle's chart.

- **Egress needs Redis** even when the server is single-node. Without Redis, the server uses an in-process message bus and has no egress store. Egress calls then fail with `egress not connected (redis required)`. [V] ([wire.go L196-218][lk-wire], [errors.go L23][lk-errors], [ioservice.go][lk-io])
- **Agents do not need Redis on a single-node server.** Agent dispatch works with the local store and the local bus. [V] ([wire.go getAgentStore][lk-wire])

**What can be shared across SFUs:**

- **Egress: no.** It has one `ws_url`, one API key and one Redis per deployment. The OSS server never sends a per-request URL or token. [V]
- **Agents worker: no.** One `ws_url` per worker. [V]
- **Redis: no, not even with a different `db` index.** psrpc uses Redis Pub/Sub, and Pub/Sub ignores database numbers. Channel names carry no per-deployment prefix. [V]
- **Can be shared:** the STT engine (an HTTP or gRPC service), the object storage service (with a separate bucket or prefix per tenant), and the container images. [I]

## Summary table

| Companion | Auth to SFU | Network out | Network in | Storage | Footprint | Shareable across SFUs/tenants |
|---|---|---|---|---|---|---|
| Egress | `api_key`/`api_secret` of the SFU. Egress mints its own room-join JWT (hidden recorder grant). [V] | SFU `ws_url` + WebRTC media path as a hidden participant [I]; Redis [V]; storage endpoint [V]; any URL a web egress loads [I] | None required. Optional `health_port`, `prometheus_port`. [V] | S3-compatible, GCS, Azure, AliOSS, or local volume. Request-level `storage` overrides config. [V] | ≥ 4 CPU / 4 GB per instance. Room composite uses 2-6 CPU and Chrome. Helm sample: requests 5 CPU / 1 Gi, limits 8 CPU / 2 Gi. [V] | No: one SFU per Egress deployment. One tenant per SFU, so one tenant. [V]/[I] |
| Redis | Password (+ `sentinel_password`); TLS optional | none | SFU and Egress (and other SFU nodes) | Room/node/egress state; Pub/Sub bus | Not documented upstream | No. Separate instance per SFU (see Redis sharing). [V]/[I] |
| Agents STT worker | `LIVEKIT_URL` + `LIVEKIT_API_KEY` + `LIVEKIT_API_SECRET` (`AgentServer` options). Registers on `/agent` with an `agent` grant. [V] | SFU WebSocket (`/agent`) and WebRTC media as a participant [V]/[I]; STT engine [V] | None. Optional health check `:8081`, optional Prometheus. [V] | None beyond the image; 10 GB ephemeral suggested [V] | Starting point 4 cores / 8 GB per agent server, 10-25 jobs (voice-agent figure, not STT-only). `load_threshold` 0.7. [V] | Worker: one SFU per process [V]. Tenants on one SFU are separated by room or `agent_name` [V]. STT engine: shareable [I]. |

## 1. Egress (recording)

**Authentication**

- Config requires `redis`, `api_key`, `api_secret` and `ws_url`. The env fallbacks are `LIVEKIT_API_KEY`, `LIVEKIT_API_SECRET` and `LIVEKIT_WS_URL`. [V] ([base.go L36-40][eg-base], [service.go NewServiceConfig][eg-service])
- Egress builds its own access token from that key and secret: `RoomJoin`, `CanSubscribe`, `Hidden`, `Recorder`, valid for 24 h. It connects with the Go SDK to `ws_url`. [V] ([pipeline.go L531-547][eg-pipeline], [protocol egress/token.go L24-44][pr-token], [sdk.go L276][eg-sdk])
- For room composite and web egress, Chrome receives `url` and `token` as template query parameters. [V] ([web.go L223-224][eg-web])
- The SFU checks the JWT against its own key provider. **The key pair must therefore be one the SFU accepts.** [V] (server side: [auth.go L93][lk-auth]) The docs describe `api_key` only as "livekit server api key" and do not say "must match" explicitly. [V] ([self-hosting/egress][doc-egress])

**Dispatch path**

- The server's `StartEgress` makes a psrpc call on the bus with topic `""`. [V] ([egress.go L273][lk-egress])
- Egress registers `StartEgress` under its `cluster_id` topic. [V] ([server.go L153][eg-server]) With the OSS server, `cluster_id` should therefore stay empty. [I]
- Egress reports state back through the `IOInfo` psrpc service: `CreateEgress` and `UpdateEgress`. [V] ([io.go L101][eg-io], [io.proto][pr-io])
- The server stores that state in the Redis store only. [V] ([ioservice.go L90-93][lk-io])

**Same Redis as the SFU: confirmed.**

- The docs say "The Egress service uses Redis messaging queues to load balance and communicate with your LiveKit server" and give the config line `redis.address: must be the same redis address used by your livekit server`. [V] ([self-hosting/egress][doc-egress], [README L55-59][eg-readme])
- The README FAQ explains "no response from egress service": "Make sure they are both able to reach the same redis db." [V] ([README L258-261][eg-readme])

**One Egress for two SFUs?** Not with the OSS server.

- `BaseConfig` holds one `Redis`, one `ApiKey` and one `WsUrl`. [V] ([base.go][eg-base])
- `rpc.StartEgressRequest` has `token` and `ws_url` fields, and Egress uses them when present. [V] ([egress.proto L78-79][pr-egress-proto], [pipeline.go L531-547][eg-pipeline])
- livekit-server v1.13.11 never sets them. [V] (no assignment in `pkg/service/egress.go` or `pkg/rtc/egress.go`) Egress therefore always falls back to its configured `ws_url` and key. [V]
- With two SFUs on different Redis instances, an Egress can subscribe to only one of them. [V]

**Network**

- Outbound to:
  - the SFU `ws_url`, then the WebRTC media path to the SFU's ICE candidates, because it joins as a participant [I]
  - Redis [V]
  - the storage endpoint [V]
  - for web egress, the page URL Chrome loads [I]
- Room composite templates are served by Egress itself on `template_port` (default 7980, `http://localhost:<port>/`). [V] ([service.go L42-43][eg-service])
- Nothing connects inbound for operation. `health_port` and `prometheus_port` default to 0 (off). The Helm sample sets them to 8080 and 9090. [V] ([README L62-65][eg-readme], [egress-sample.yaml][helm-eg-sample])
- TURN: not mentioned in the Egress docs. Not needed if Egress has a direct route to the SFU's RTC ports. [I]

**Storage**

- Upload targets are S3-compatible, Azure, GCP or AliOSS, set in config `storage`. A `backup` storage is used after a failed upload. [V] ([README L89-133][eg-readme])
- Precedence is output `storage`, then request `storage`, then server config. [V] ([egress outputs § Where storage is configured][doc-outputs])
- Request-level `S3Upload` carries its own `access_key`, `secret`, `endpoint` and `bucket`. [V] ([livekit_egress.proto L296-308][pr-egress-lk-proto])
- Some S3 options (proxy, retries) are config-only. [V] ([README L98][eg-readme])
- Local files are possible through a mounted volume. `disallow_local_storage` forces an upload config. [V] ([README FAQ][eg-readme], [base.go L48][eg-base])

**Footprint**

- Docs: "at least **4 CPUs** and **4 GB** of memory" per instance. "RoomComposite egress can use anywhere between 2-6 CPUs." A video TrackEgress does not transcode, so hundreds can run per instance. [V] ([self-hosting/egress][doc-egress])
- The Helm docs say "Each instance can record one room at a time". [V] ([self-hosting/egress][doc-egress])
- Admission uses CPU cost weights against `max_cpu_utilization` (0.8). Code defaults: room composite 4, audio room composite 1, web 4, participant 2, track composite 1, track 0.5. [V] ([service.go L32-39][eg-service])
- The README example shows other values (room composite 3.0, track 1.0) as overrides. [V]
- `memory_cost` and `max_memory` exist but have no default (0 means off). [V] ([service.go L91-111][eg-service])
- The Helm sample comment suggests requests of 5 CPU / 1024 Mi and limits of 8 CPU / 2048 Mi, with `terminationGracePeriodSeconds: 3600`. [V] ([egress-sample.yaml][helm-eg-sample])
- Chrome sandbox is off by default and needs a seccomp profile to enable. [V] ([README L229-248][eg-readme])

## 2. Redis

**What the server uses it for**

- When `redis` is configured the server "automatically switches to a distributed setup by using Redis for room data as well as a message bus". [V] ([self-hosting/distributed][doc-distributed], [config-sample.yaml L19-21][lk-sample])
- Without Redis it logs "using single-node routing" and uses `LocalStore` and `psrpc.NewLocalMessageBus`. [V] ([interfaces.go L166-183][lk-ifaces], [wire.go L196-209][lk-wire])
- Keys are fixed, with no prefix: `nodes` (node registry), `room_node_map`, `rooms`, `room_internal`, `egress`, `ended_egress`, `egress:room:*`, `room_participants:*`, `room_lock:*`, `agent_dispatch:*`, `agent_job:*`, and ingress keys. [V] ([redisrouter.go L35-41][lk-router], [redisstore.go L40-66][lk-store])
- Each node `HSET`s itself into `nodes`. [V] ([redisrouter.go L74][lk-router]) The room allocator picks from every node returned by `ListNodes`. [V] ([roomallocator.go L155-169][lk-alloc])

**What needs Redis**

- Egress, Ingress and SIP need Redis even on one node (`... not connected (redis required)`). [V] ([errors.go L23-44][lk-errors])
- Agents do not: `getAgentStore` accepts `LocalStore`. [V] ([wire.go L229-238][lk-wire]) Multi-node agent dispatch uses the same psrpc bus (`AgentInternal`) and so needs Redis when nodes are separate. [V]/[I] ([agent.proto][pr-agent-proto])
- The deployment docs call Redis "recommended for production deploys". [V] ([self-hosting/deployment][doc-deployment])

**Modes** ([redis.go L33-160][pr-redis], [config-sample.yaml L21-51][lk-sample])

- Supported: single `address`; Sentinel (`sentinel_master_name`, `sentinel_addresses`, `sentinel_username`, `sentinel_password`); Cluster (`cluster_addresses`, `max_redirects`). [V]
- Also: `username`, `password`, `db`, `tls` (deprecated `use_tls`), timeouts and pool settings. [V]
- "the db key will not be used due to cluster mode not support it". [V]
- Egress embeds the same `RedisConfig` type. [V] ([base.go L37][eg-base])

## 3. Self-hosted STT worker (livekit/agents)

**Authentication and dispatch**

- `AgentServer` / `ServerOptions` take `ws_url`, `api_key` and `api_secret`. They default to `LIVEKIT_URL`, `LIVEKIT_API_KEY` and `LIVEKIT_API_SECRET`. [V] ([worker.py L239-250, L362-364][ag-worker])
- The worker opens a WebSocket to `<url>/agent`. [V] ([worker.py L1199][ag-worker]) The server requires a token with the `agent` video grant there. [V] ([server.go L134][lk-server], [agentws.go L54-56][lk-agentws])
- `LIVEKIT_TOKEN` "token mode" (no secret in the worker) needs agent protocol 2. livekit-server v1.13.11 reports agent protocol 1, so a self-hosted worker must hold the API key and secret. [V] ([worker.py L76, L1247-1251][ag-worker], [agent/worker.go L52][lk-agent-worker], [agenthandler.go L135][lk-agenthandler])
- The server balances jobs round-robin, one job per agent server, and reassigns on timeout. [V] ([self-hosted deployments § Load balancing][doc-agents-deploy])
- Setting `agent_name` turns off automatic dispatch. Jobs then come only from token `RoomAgentDispatch` or the `AgentDispatchService` API. [V] ([worker.py L231][ag-worker], [agent-dispatch][doc-dispatch])

**Network**

- "agent servers do not need to expose any inbound hosts or ports". The optional health check listens on `0.0.0.0:8081`. [V] ([self-hosted deployments § Networking][doc-agents-deploy])
- Each job joins the room as a participant over WebRTC (the multi-user transcriber subscribes to each participant's audio). It therefore needs the SFU's ICE candidates or TURN. [I] ([multi-user-transcriber.py][ag-multi])
- Outbound to the STT engine. [V]

**Transcription delivery**

- With `AgentSession`, STT transcripts are published on the `lk.transcription` text stream. Each carries `lk.transcribed_track_id`, and the sender is the transcribed participant. [V] ([text & transcriptions][doc-text])
- `text_output=False` disables publishing. [V] Any other delivery path, such as XMPP, would be the worker's own code (e.g. `transcription_node` or `conversation_item_added`). [I]
- `TranscriptionReceived` / `publish_transcription()` are deprecated. [V]

**Footprint**

- No storage needs beyond the image (< 1 GB). "10GB of ephemeral storage should be more than enough". [V] ([self-hosted deployments § Storage][doc-agents-deploy])
- "4 cores and 8GB per agent server … 10-25 concurrent jobs". In a load test, 30 Silero-VAD voice agents used about 3.8 cores and 2.8 GB. [V] ([self-hosted deployments § Memory and CPU][doc-agents-deploy])
- These figures exclude a local STT model's own CPU or GPU. [I]
- Defaults: `load_threshold` 0.7 (prod), `job_memory_warn_mb` 1000, `job_memory_limit_mb` 0 (off), `num_idle_processes` min(cpus, 4). [V] ([worker.py L160, L204-228][ag-worker])
- Grace period: "10+ minute" `terminationGracePeriodSeconds` for voice apps. [V] ([self-hosted deployments § Rollout][doc-agents-deploy])

**Sharing**

- One worker process has one `ws_url`, so it serves one SFU. [V] ([worker.py L239][ag-worker]) Several SFUs mean several worker deployments (or processes). [I]
- On one SFU, rooms from several tenants can be told apart by `agent_name` and dispatch metadata. [V] ([agent-dispatch][doc-dispatch]) In Waddle a dedicated SFU has one tenant, so this is moot. [I]

**Self-hostable STT plugins in-tree at 1.9.1** [V]

| Plugin | Self-hosting support |
|---|---|
| `nvidia` | "Use your self-hosted NIM server" (gRPC `server`, `use_ssl`). [nvidia README][ag-nvidia] |
| `openai` | `base_url` "Custom base URL for OpenAI API". [openai stt.py][ag-openai] Pointing it at a self-hosted OpenAI-compatible Whisper server is [I]. Whisper-style models need VAD + `StreamAdapter` because they "don't support streaming input". [STT docs § VAD and StreamAdapter][doc-stt] |
| `speechmatics` | `base_url` / `SPEECHMATICS_RT_URL` for "a self-hosted endpoint". Its default endpoint is `wss://eu2.rt.speechmatics.com/v2/agent`. [speechmatics README][ag-speechmatics] |
| `reson8` | `base_url` for "Self-hosted deployments". [reson8 README][ag-reson8] |

There is no in-process local Whisper or faster-whisper STT plugin in `livekit-plugins/` at this tag. [V] (directory listing) A local model would run as a separate service or as custom STT code. [I] Upstream gives no EU-residency statement beyond the Speechmatics default endpoint above.

## Redis sharing between separate SFUs

**Same Redis and same `db`: the deployments merge into one cluster.** [I] (strongly supported by the source)

- Every node writes itself into the shared `nodes` hash. The allocator selects from all nodes, so a room requested on SFU A can be placed on a node of SFU B and signalling bridged over psrpc. [V] for the mechanism ([redisrouter.go][lk-router], [roomallocator.go][lk-alloc], [self-hosting/distributed][doc-distributed])
- `rooms`, `egress` and `agent_dispatch:*` keys collide by room name. [V] ([redisstore.go][lk-store])

**Same Redis, different `db`: keys are separated, but the message bus is not.** [V]

- psrpc's Redis bus uses plain `SUBSCRIBE` / `PUBLISH`. [V] ([redisbus.go L68, L425][ps-redisbus])
- Redis states: "Pub/Sub has no relation to the key space … including database numbers. Publishing on db 10, will be heard by a subscriber on db 1." [V] ([redis.io Pub/Sub § Database & Scoping][redis-pubsub])
- psrpc channel names are `SRV.<service>[.<topic>…][.Q]` and `CLI.<service>.<clientID>.<kind>`. They contain no deployment identifier. [V] ([channels.go L36-128][ps-channels])
- `PSRPCConfig` has no prefix option. [V] ([typed_api.go L33-39][pr-psrpcconf])
- Consequences [I]:
  - `StartEgress` (topic `""`) from SFU A can be taken by SFU B's Egress, which would then join SFU B's `ws_url`.
  - Egress `IOInfo.CreateEgress` / `UpdateEgress` can be answered by the other SFU and stored in the wrong db.
  - Agent `JobRequest` topics are the agent namespace and name, so they would also cross.
- Node-addressed channels (signal, keepalive) use random node IDs and would not collide. [I]
- Cluster mode cannot use `db` at all. [V] ([config-sample.yaml L51][lk-sample])

**Conclusion:** one Redis instance (or Sentinel group) per SFU, shared only by that SFU's own nodes and its own Egress. [I] (from the facts above)

Running several small Redis instances on shared infrastructure is fine, because isolation is per instance. [I] An ACL per tenant would not help either: channel names carry no tenant prefix to scope an ACL by. [I]

## Ingress and SIP

Both are optional companions. Both use the same Redis bus and fail with "redis required" when it is absent. [V] ([errors.go][lk-errors]) They are not needed for recording or captions and were not researched further.

## Unverified / could not confirm

- No upstream sizing for Redis memory or CPU for an SFU + Egress.
- No upstream statement on whether Egress or agent workers need TURN. They use whatever ICE candidates the SFU returns. With Waddle's `use_external_ip: true`, in-cluster companions would be handed the node's public IP. Whether hairpin routing works on Waddle's node was not checked.
- Not read in code: whether the `egress_client` affinity function picks among *all* subscribers on a shared bus. The cross-SFU capture of `StartEgress` is inferred from channel naming plus Redis Pub/Sub semantics, not tested.
- Agents dispatch across nodes over Redis was not traced end-to-end. The single-node local path was.
- CPU and memory of a self-hosted STT engine (Whisper-class, Parakeet NIM) is not documented in LiveKit sources.
- livekit-helm charts lag the releases (`egress` 1.14.1, `livekit-server` 1.11.0). Values were read from `master`, not a release.

## Sources

- [doc-egress]: https://docs.livekit.io/transport/self-hosting/egress/
- [doc-outputs]: https://docs.livekit.io/transport/media/ingress-egress/egress/outputs/#where-storage-is-configured
- [doc-distributed]: https://docs.livekit.io/transport/self-hosting/distributed/
- [doc-deployment]: https://docs.livekit.io/transport/self-hosting/deployment/
- [doc-agents-deploy]: https://docs.livekit.io/deploy/custom/deployments/
- [doc-dispatch]: https://docs.livekit.io/agents/server/agent-dispatch/
- [doc-text]: https://docs.livekit.io/agents/multimodality/text/#transcriptions
- [doc-stt]: https://docs.livekit.io/agents/models/stt/
- [redis-pubsub]: https://redis.io/docs/latest/develop/pubsub/#database--scoping
- [lk-wire]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/wire.go#L189-L238
- [lk-errors]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/errors.go#L23-L44
- [lk-io]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/ioservice.go#L90-L93
- [lk-egress]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/egress.go#L237-L273
- [lk-auth]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/auth.go#L93
- [lk-ifaces]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/routing/interfaces.go#L166-L183
- [lk-router]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/routing/redisrouter.go#L35-L82
- [lk-store]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/redisstore.go#L40-L66
- [lk-alloc]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/roomallocator.go#L155-L169
- [lk-sample]: https://github.com/livekit/livekit/blob/v1.13.11/config-sample.yaml#L19-L51
- [lk-server]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/server.go#L134
- [lk-agentws]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/agentws.go#L54-L56
- [lk-agent-worker]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/agent/worker.go#L52
- [lk-agenthandler]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/agenthandler.go#L135
- [eg-readme]: https://github.com/livekit/egress/blob/v1.15.0/README.md
- [eg-base]: https://github.com/livekit/egress/blob/v1.15.0/pkg/config/base.go#L32-L48
- [eg-service]: https://github.com/livekit/egress/blob/v1.15.0/pkg/config/service.go#L30-L125
- [eg-pipeline]: https://github.com/livekit/egress/blob/v1.15.0/pkg/config/pipeline.go#L528-L548
- [eg-sdk]: https://github.com/livekit/egress/blob/v1.15.0/pkg/pipeline/source/sdk.go#L276
- [eg-web]: https://github.com/livekit/egress/blob/v1.15.0/pkg/pipeline/source/web.go#L223-L224
- [eg-server]: https://github.com/livekit/egress/blob/v1.15.0/pkg/server/server.go#L115-L153
- [eg-io]: https://github.com/livekit/egress/blob/v1.15.0/pkg/info/io.go#L101-L151
- [pr-redis]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/redis/redis.go#L33-L160
- [pr-token]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/egress/token.go#L24-L44
- [pr-egress-proto]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/rpc/egress.proto#L25-L79
- [pr-egress-lk-proto]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/livekit_egress.proto#L296-L308
- [pr-io]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/rpc/io.proto#L30-L36
- [pr-agent-proto]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/rpc/agent.proto#L26-L48
- [pr-psrpcconf]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/rpc/typed_api.go#L33-L39
- [ps-channels]: https://github.com/livekit/psrpc/blob/v0.8.2/pkg/info/channels.go#L36-L128
- [ps-redisbus]: https://github.com/livekit/psrpc/blob/v0.8.2/pkg/bus/redisbus/redisbus.go#L63-L68
- [ag-worker]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-agents/livekit/agents/worker.py
- [ag-multi]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/examples/other/transcription/multi-user-transcriber.py
- [ag-nvidia]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-nvidia/README.md
- [ag-openai]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-openai/livekit/plugins/openai/stt.py#L188-L245
- [ag-speechmatics]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-speechmatics/README.md
- [ag-reson8]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-reson8/README.md
- [helm-eg-sample]: https://github.com/livekit/livekit-helm/blob/9772f75dda281412989c56531e63287dc52dea29/egress-sample.yaml

[doc-egress]: https://docs.livekit.io/transport/self-hosting/egress/
[doc-outputs]: https://docs.livekit.io/transport/media/ingress-egress/egress/outputs/#where-storage-is-configured
[doc-distributed]: https://docs.livekit.io/transport/self-hosting/distributed/
[doc-deployment]: https://docs.livekit.io/transport/self-hosting/deployment/
[doc-agents-deploy]: https://docs.livekit.io/deploy/custom/deployments/
[doc-dispatch]: https://docs.livekit.io/agents/server/agent-dispatch/
[doc-text]: https://docs.livekit.io/agents/multimodality/text/#transcriptions
[doc-stt]: https://docs.livekit.io/agents/models/stt/
[redis-pubsub]: https://redis.io/docs/latest/develop/pubsub/#database--scoping
[lk-wire]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/wire.go#L189-L238
[lk-errors]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/errors.go#L23-L44
[lk-io]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/ioservice.go#L90-L93
[lk-egress]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/egress.go#L237-L273
[lk-auth]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/auth.go#L93
[lk-ifaces]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/routing/interfaces.go#L166-L183
[lk-router]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/routing/redisrouter.go#L35-L82
[lk-store]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/redisstore.go#L40-L66
[lk-alloc]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/roomallocator.go#L155-L169
[lk-sample]: https://github.com/livekit/livekit/blob/v1.13.11/config-sample.yaml#L19-L51
[lk-server]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/server.go#L134
[lk-agentws]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/agentws.go#L54-L56
[lk-agent-worker]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/agent/worker.go#L52
[lk-agenthandler]: https://github.com/livekit/livekit/blob/v1.13.11/pkg/service/agenthandler.go#L135
[eg-readme]: https://github.com/livekit/egress/blob/v1.15.0/README.md
[eg-base]: https://github.com/livekit/egress/blob/v1.15.0/pkg/config/base.go#L32-L48
[eg-service]: https://github.com/livekit/egress/blob/v1.15.0/pkg/config/service.go#L30-L125
[eg-pipeline]: https://github.com/livekit/egress/blob/v1.15.0/pkg/config/pipeline.go#L528-L548
[eg-sdk]: https://github.com/livekit/egress/blob/v1.15.0/pkg/pipeline/source/sdk.go#L276
[eg-web]: https://github.com/livekit/egress/blob/v1.15.0/pkg/pipeline/source/web.go#L223-L224
[eg-server]: https://github.com/livekit/egress/blob/v1.15.0/pkg/server/server.go#L115-L153
[eg-io]: https://github.com/livekit/egress/blob/v1.15.0/pkg/info/io.go#L101-L151
[pr-redis]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/redis/redis.go#L33-L160
[pr-token]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/egress/token.go#L24-L44
[pr-egress-proto]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/rpc/egress.proto#L25-L79
[pr-egress-lk-proto]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/livekit_egress.proto#L296-L308
[pr-io]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/rpc/io.proto#L30-L36
[pr-agent-proto]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/protobufs/rpc/agent.proto#L26-L48
[pr-psrpcconf]: https://github.com/livekit/protocol/blob/46332a036e252b59880320f00376273630232005/rpc/typed_api.go#L33-L39
[ps-channels]: https://github.com/livekit/psrpc/blob/v0.8.2/pkg/info/channels.go#L36-L128
[ps-redisbus]: https://github.com/livekit/psrpc/blob/v0.8.2/pkg/bus/redisbus/redisbus.go#L63-L68
[ag-worker]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-agents/livekit/agents/worker.py
[ag-multi]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/examples/other/transcription/multi-user-transcriber.py
[ag-nvidia]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-nvidia/README.md
[ag-openai]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-openai/livekit/plugins/openai/stt.py#L188-L245
[ag-speechmatics]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-speechmatics/README.md
[ag-reson8]: https://github.com/livekit/agents/blob/livekit-agents%401.9.1/livekit-plugins/livekit-plugins-reson8/README.md
[helm-eg-sample]: https://github.com/livekit/livekit-helm/blob/9772f75dda281412989c56531e63287dc52dea29/egress-sample.yaml

# LiveKit versions and changes since Waddle's pins (2026-12-06)

Research for [#3269](https://github.com/waddle-social/waddle/issues/3269), part of the map [#3268](https://github.com/waddle-social/waddle/issues/3268).
It updates the earlier research on [#1490](https://github.com/waddle-social/waddle/issues/1490) (2026-07-26) and does not repeat it.
Read #1490 for the v1.11.0 to v1.13.4 groundwork, the release cadence and the version-currency policy.

**How to read this file.** Every version and release date was read on 2026-12-06 from `gh release list` or `gh release view` on the upstream repository.
Each claim cites its source.
"Verified" means read from a primary source: a release note, a merged pull request, the tagged source, or docs.livekit.io.
"Not verified" means inferred, or not checked against a running system.
Nothing here was run against a LiveKit server.

## 1. Version table

| Component | Waddle pin (where) | Latest stable (date) | Gap |
|---|---|---|---|
| livekit-server | v1.11.0 (`infrastructure/waddle.cloud/charts/livekit-sfu/Chart.yaml` appVersion and `values.yaml` image tag; `gitops/livekit-sfu/helmrelease.yaml` `image.tag`) | **v1.13.11** (2026-10-25) | 2 minors, 12 releases |
| LiveKit Egress | not deployed | **v1.15.0** (2026-10-06) | n/a |
| Agents, Python `livekit-agents` | not used | **1.9.1** (2026-12-02) | n/a |
| Agents, Node `@livekit/agents` | not used | **1.11.1** (2026-12-02) | n/a |
| `livekit-client` (web) | `^2.21.0`, locked 2.21.0 (`chat/package.json`, `chat/bun.lock`) | **2.26.2** (2026-12-02) | 5 minors |
| `@livekit/track-processors` (web) | `^0.7.2`, locked 0.7.2 | **0.9.0** (2026-12-02) | 2 minors (0.x, so the caret range does not reach them) |
| client-sdk-swift (Apple) | **2.19.0**, `exactVersion` (`apps/apple/Waddle.xcodeproj/project.pbxproj`; `Package.resolved` also pins `livekit-ffi-xcframework` 0.13.1 and `webrtc-xcframework` 150.7871.4) | **2.20.1** (2026-11-25) | 1 minor |
| client-sdk-android | 2.27.0 (`apps/android/gradle/libs.versions.toml`) | **v2.31.0** (2026-11-24) | 4 minors |
| Rust `livekit` crate (Linux) | `0.12`, locked 0.12.1 (`apps/linux/Cargo.toml`, `apps/linux/Cargo.lock`) | **0.12.2** (2026-12-02) | 1 patch |
| `server/crates/waddle-sfu` | No LiveKit crate. It hand-rolls HS256 JWTs, Twirp `RoomService` calls and webhook verification with `jsonwebtoken` 10.4 | n/a | see §3 |

Sources: `gh release list` for `livekit/livekit`, `livekit/egress`, `livekit/agents`, `livekit/agents-js`, `livekit/client-sdk-js`, `livekit/client-sdk-swift`, `livekit/client-sdk-android`, `livekit/rust-sdks` and `livekit/track-processors-js` (all verified).
`livekit/livekit` has no tag after v1.13.11, but `master` is 165 commits ahead of it (GitHub compare `v1.13.11...master`, verified); see §2.4.

## 2. livekit-server v1.11.0 to v1.13.11

The notes for v1.12.0 and v1.13.1 to v1.13.4 are summarised on #1490.
This section covers what matters to Waddle, with the releases after v1.13.4 read in full.

### 2.1 TURN (the main break): re-verified

- **v1.12.0** introduced a TURN permission handler and credential expiry. Relays to restricted peers (loopback, link-local, private, multicast, unspecified) are denied by default, `allow_restricted_peer_cidrs` and `deny_peer_cidrs` are new, and a new `ttl_seconds` defaults to 300. The note says: "backwards compatibility will be removed in the next release". (Release notes for [v1.12.0](https://github.com/livekit/livekit/releases/tag/v1.12.0), PRs #4505, #4515, #4524, #4526. Verified.)
- The TTL is checked only when an allocation is created (#4526, "Apply ttl check only when authenticate allocation creating"). A running allocation outlives its credential, but any new Allocate, for example after an ICE restart, needs a fresh one. (Release note, verified; runtime behaviour not tested.)
- **v1.13.1** removed the compatibility path for TURN auth without a TTL ([livekit/livekit#4539](https://github.com/livekit/livekit/pull/4539), merged 2026-05-22). (Verified.)
- **v1.13.6** validates the TURN config ([#4742](https://github.com/livekit/livekit/pull/4742)). Embedded `turn.ttl_seconds` values of 0 or less now fall back to 300, and values above 24 h are capped at 86400. Before, 0 produced credentials that expired at once. A malformed CIDR in the allow or deny list now fails startup. Secret files must not be empty. (PR body, and `ClampTURNTTLSeconds` in `pkg/config/config.go` at v1.13.11. Verified.)
- **v1.13.6** adds a per-participant cap on concurrent relay allocations, `turn.per_user_relay_allocation_limit`, default 12 ([#4744](https://github.com/livekit/livekit/pull/4744), [#4745](https://github.com/livekit/livekit/pull/4745); `DefaultTURNPerUserRelayAllocationLimit = 12` at v1.13.11). An allocation over the cap gets `486 Allocation Quota Reached`. (Verified.)
- **v1.13.7** lets the TURN TCP listener accept the PROXY protocol, through `turn.proxy_protocol` and `proxy_protocol_trusted_cidrs` (#4852; config struct at v1.13.11). (Verified.)
- **v1.13.10** refuses RFC 6062 TCP relays for embedded and standalone TURN alike. Relays to the host's own addresses may now go only to its RTC media UDP ports, and CGNAT, NAT64 and a few other ranges join the restricted set ([#4992](https://github.com/livekit/livekit/pull/4992)). WebRTC clients never ask for TCP relays, according to the PR. (Verified from the PR. Not verified: how "this host" is decided for a pod behind a NodePort.)
- **v1.13.11** supports a file-backed username and credential for external TURN servers in `rtc.turn_servers` (#4784). External TURN with a `secret` mints credentials with a default TTL of 14400 s when `ttl` is 0, capped at 24 h (`DefaultExternalTURNTTLSeconds`, `TURNServerConfig.TTL` at v1.13.11). (Verified.) This matters for the shared coturn chosen in #1447.

**Waddle's TURN config today (verified by reading the repo).**
The facts given to this ticket have changed since #1490:

- The chart default is **no longer off**. PR #1625 (`65bf8ae64`) set `livekit.turn.enabled: true` in `charts/livekit-sfu/values.yaml`, with `domain: turn.waddle.social`, `ttl_seconds: 3600` and `allow_restricted_peer_cidrs: []`. The gitops HelmRelease sets the same values explicitly. Chart and production now agree that TURN is on.
- `ttl_seconds: 3600` matches the 3600 s waddle-server uses for the credentials it mints (`LIVEKIT_TURN_TTL_SECONDS`, `server/crates/waddle-sfu/src/config.rs`). 3600 is inside the v1.13.6 bounds [1, 86400], so it passes unchanged on v1.13.11. Upstream's default is 300 s, and leaving the key unset would allow only 5 minutes for a new Allocate.
- The chart comment says v1.11.0 tolerates the v1.12-only keys because the container runs with `--disable-strict-config`. (Repo comment; not checked against a v1.11.0 binary.)
- The unchanged core problem is #1447. Embedded TURN cannot validate Waddle's coturn-REST credentials, and clients treat Waddle's XEP-0215 list as authoritative. #1447 settles on a shared coturn and a `rtc.turn_servers` `secret`. Once that lands, the embedded-TURN items above (`ttl_seconds`, CIDRs, quota, the TCP relay refusal) stop applying to production, and the external-TURN TTL default of 14400 s applies instead, unless `ttl` is set.

### 2.2 Webhook payloads

What Waddle reads (`server/crates/waddle-sfu/src/webhook.rs`): `event`, `id`, `createdAt` as a ProtoJSON int64 string, `room.name`, `room.sid`, and `participant` identity, sid and attributes for `participant_joined`, `participant_left` and `participant_connection_aborted`, plus `room_finished`. Every other event falls into `Other`.

- The documented envelope is unchanged: `id`, `createdAt` and `event`, plus per-event `room`, `participant`, `track`, `egressInfo`, `ingressInfo` or `job`, sent as `Content-Type: application/webhook+json` with a JWT carrying the payload's sha256 in `Authorization` ([docs.livekit.io webhooks](https://docs.livekit.io/home/server/webhooks/). Verified 2026-12-06).
- **New events** since v1.11.0: `agent_job_pending`, `agent_job_started` and `agent_job_ended`. The docs mark `agent_job_ended` as "LiveKit Cloud only". On agent job events the top-level `room` carries only `sid` and `name`. (Docs; `livekit/protocol` commits #1711 on 2026-08-13 and #1860 on 2026-10-20 to `livekit_webhook.proto`. Verified.) Waddle's `#[serde(other)]` arm absorbs them, and the room-name peek used for tenant routing still finds `room.name`. (Read from code; not run.)
- **v1.13.6** "Expand room details in webhook events" ([#4730](https://github.com/livekit/livekit/pull/4730)) is opt-in through `room.enable_full_room_in_webhooks` and affects track events only. (Verified from the PR diff.)
- A room-ended reason was added to telemetry (`livekit/protocol` #1748, 2026-08-29). This is telemetry; whether it reaches the webhook payload was not verified.
- **v1.13.5** logs the webhook delivery status (#4699, #4700). This helps #1616. (Verified.)
- Signing: the server still signs webhook JWTs with HS256 and sets `exp`. `livekit/protocol` moved from go-jose to golang-jwt (`auth/accesstoken.go` in the compare `v1.45.3...46332a036e25`, which are the protocol versions pinned by server v1.11.0 and v1.13.11). Waddle's verifier requires HS256 and `exp` with 30 s leeway, so it stays compatible. (Verified by reading both sides; not run.)

### 2.3 Token grants

What Waddle mints: join tokens with HS256, `iss`, `sub`, `iat`, `nbf`, `exp` and `video{roomJoin, room, canPublish, canSubscribe, canPublishData, canUpdateOwnMetadata}`, plus attributes (`token.rs`). Admin tokens carry `roomAdmin`, `roomCreate` or `roomList` (`admin.rs`).

- **`exp` is now required, and only HS256 is accepted.** `livekit/protocol` `auth/verifier.go` requires `exp` ([protocol#1706](https://github.com/livekit/protocol/pull/1706), 2026-08-10) and limits signing methods to HS256 with one minute of leeway (protocol#1606). Both are in the protocol version v1.13.11 pins. (Verified.) Waddle always sets `exp` and uses HS256, so it is unaffected.
- New optional grant fields: `canManageAgentSession`, `agentEndpoint` and `agentThread` (`auth/grants.go` diff, verified). They are additive. On `master` only, the protocol gained EdDSA key support (protocol#1985, 2026-11-17), which is not in a server release yet.
- **v1.12.0:** a token with the `roomCreate` grant now auto-creates its room on join (#4320), and room tags are applied from the JWT room config (#4518). Waddle's join tokens carry no `roomCreate`; only the DeleteRoom admin token does, and that token is not used to join. (Verified from code and the PR.)
- **v1.13.2:** a refreshed token keeps its original expiry (#4580), and all metadata is capped at 512 KiB (#4602). Waddle's attributes are small. (Verified from the release note.)
- **v1.13.6:** API request bodies are capped at 10 MiB by default (`limit.max_api_request_body_size`, #4757). Waddle's Twirp calls are tiny. (Verified.)

### 2.4 Other changes that touch Waddle's config

- **Prometheus.** `prometheus_port` has been deprecated for a while. v1.13.8 removed it from `config-sample.yaml` ([#4928](https://github.com/livekit/livekit/pull/4928), a docs-only change). v1.13.11 still maps it to `prometheus.port` with a warning (`pkg/service/server.go` at v1.13.11). v1.13.6 fails startup when only one of `prometheus.username` and `prometheus.password` is set (#4749). Waddle's chart renders top-level `livekit.prometheus_port: 6789`, which **still works on v1.13.11 but logs a deprecation warning**. Moving to `prometheus: {port: 6789}` is a small chart change worth doing in the upgrade. (Verified.)
- **v1.13.6** removed H.264 baseline `42001f` from the default codecs (#4723). Not verified: whether any Waddle client depends on it (web sets codecs in `chat/src/lib/calls/video-codec/`).
- **v1.13.8** broke egress start (#4955), and **v1.13.9** reverted that. Use neither v1.13.8 nor anything before v1.13.9 with Egress. (Verified from the v1.13.9 note.)
- **v1.13.2** adds the "egress v2 api" (#4592), egress v1.14.0 implements it, and v1.13.6 bumped protocol for "UpdateEgress removal" (#4774). (Verified from release notes.)
- **v1.13.11** builds with Go 1.27.3 on a rebuilt alpine image after the eMudhra CA compromise (#5034, #5044). (Verified.)
- **Unreleased on `master`** (165 commits after v1.13.11, read from the compare on 2026-12-06): a token revocation list (#4344); token room configuration checked against limits on join (#5080), with an option to warn instead of reject (#5298); signal protocol bumped to **19** (`CurrentProtocol` is 17 at v1.11.0, 18 at v1.13.11 and 19 on master); X25519MLKEM768 offered for DTLS (#5310); Redis ACL rules documented (#4968); and a fix that keeps parsing ended egress entries whose room name contains `|` (#5304). These will be in the next release, whatever its number. No date is announced. (Verified as merged; their release is not.)

### 2.5 Redis

- Single-node livekit-server needs no Redis. "Redis is required as shared data store and message bus" in distributed mode, and configuring Redis switches the server to distributed mode ([docs: distributed](https://docs.livekit.io/home/self-hosting/distributed/). Verified.)
- Egress needs Redis, and "must be the same redis address used by your livekit server". The docs recommend at least 4 CPUs and 4 GB per Egress instance; RoomComposite uses 2 to 6 CPUs ([docs: egress](https://docs.livekit.io/home/self-hosting/egress/). Verified). **Recording therefore forces Redis onto the SFU**, and the SFU then runs in distributed mode even as one pod.
- Sentinel (`sentinel_master_name`, `sentinel_addresses`, `sentinel_username`, `sentinel_password`), Cluster (`cluster_addresses`) and TLS are all supported (`config-sample.yaml` at v1.13.11. Verified).
- The docs state **no minimum Redis version**. The ACL guide merged after v1.13.11 (#4968) was tested against Redis 8.10.2, and lists the command families the server needs: `+@connection`, `+@scripting`, and `+cluster` in cluster mode. (Verified from the PR body.)
- Mixing server versions in one cluster: the docs say nothing about it (verified absent). The plan in #1507 still holds: upgrade the single pod before any HA work.

## 3. Egress

- v1.13.0 to **v1.15.0**. v1.14.0 brought a new A/V sync engine, the egress v2 API, and handlers that no longer join the message bus but are served by the service process over IPC. Egress now fails instead of reporting success when it loses the room. v1.15.0 is a security release: Chrome 154 closes two V8 remote-code-execution bugs exploited in the wild, and Egress runs Chrome unsandboxed unless `enable_chrome_sandbox` is set. It also rejects a request-supplied S3 `assume_role_external_id` by default. (Release notes v1.14.0, v1.14.1 and v1.15.0. Verified.)
- No release note names a minimum server version. Pair Egress v1.15.0 with server v1.13.9 or later because of the v1.13.8 regression. #1564 recorded a local compatibility pass of Egress v1.15.0 with server v1.13.11 on Sentinel on 2026-10-31. That was a repo test, not re-run here.

## 4. Agents (speech-to-text for live captions)

- Python `livekit-agents` is at **1.9.1** (2026-12-02); 1.9.0 shipped 2026-11-25. Node `@livekit/agents` is at **1.11.1**. Neither is used in Waddle today. Live captions (#1524) wait for a trigger, with self-hosted STT for EU residency.
- 1.9.0 breaks the answering-machine-detection API and Tavus `DEFAULT_FACE_ID`. Remote sessions now need `livekit-protocol>=1.1.31`. It also changes STT defaults for AssemblyAI and Gnani, which are hosted providers and so excluded by the residency rule. (Release note. Verified.)
- On the server side, v1.12.0 to v1.13.11 added agent deployment and environment, job-assignment URLs, HTTP endpoint data planes and job redaction flags (release notes). Nothing in them stops a self-hosted agent worker from connecting to v1.13.11, but no compatibility matrix was found. (Not verified.)
- Client SDKs moved transcription to `lk.transcription` text streams. JS 2.25.0 deprecates the `TranscriptionReceived` events and the `TranscriptionSegment` type. #1524 already rules that captions travel over XMPP, never a LiveKit data channel, so this matters only for what the worker reads, not for clients.

## 5. Client SDKs

### Web: `livekit-client` 2.21.0 to 2.26.2

No release in the range has a "breaking" or "ATTENTION" note (release notes v2.22.0 to v2.26.2, verified). Points to check:

- **2.23.0:** audio contexts are released on disconnect. A track kept across rooms (`disconnect({stopTracks:false})`) loses its audio processor and must call `setProcessor` again. Under `webAudioMix`, every attached element is muted. This touches the AI noise filter (`chat/src/lib/calls/ai-noise-filter/`).
- **2.24.0:** `Room` is split into `CoreRoom` plus extensions, with a new experimental `livekit-client/core` entry. The default `Room` export is unchanged.
- **2.24.0 and 2.25.0:** negotiated data channels need server protocol 18, which v1.13.11 has. Freeing a stopped transceiver's encoder (about 95 MB per screen share in Chrome) needs **protocol 19, which no server release has yet** (§2.4). Against v1.11.0 (protocol 17), both fall back.
- **2.25.0:** client protocol 3, and transcription events are rebuilt from `lk.transcription`.
- `@livekit/track-processors` 0.9.0: `update()` and `updateTransformerOptions()` no longer accept `segmenterOptions`, `assetPaths` or `maskBlending`, which is a type error. Waddle passes these only to the constructor and then calls `switchTo` (`chat/src/lib/calls/background-effect/processor.ts`), so it should be unaffected. 0.9.0 still depends on `@mediapipe/tasks-vision` 0.10.14, so the self-hosted MediaPipe assets need no change (`package.json` at v0.7.2 and v0.9.0. Verified).

### Apple: client-sdk-swift 2.19.0 to 2.20.1

- 2.20.0 raises the toolchain floor to **Xcode 26 (Swift 6.2)** (#1211), moves signalling WebSockets to Network.framework (#1191), adopts LiveKitFFI data-stream additions, and attributes received data to the server-stamped sender identity (#1187). 2.20.1 negotiates Opus NACK in single-PC mode. (Release notes. Verified.) Not verified: the Xcode version Waddle's Apple CI uses. `Package.swift` declares tools 6.0.

### Android: client-sdk-android 2.27.0 to 2.31.0

- **2.28.0:** custom `RTCConfiguration`s now pick up server-provided ICE servers when the user list is empty (#993). This is relevant to the TURN path in #1447.
- **2.28.1:** `CachingTokenSource` requires `exp`.
- **2.29.0:** data tracks, plus a new dependency on `io.livekit:livekit-uniffi-android`, the shared Rust core, which adds native libraries and APK size.
- **2.29.2:** libwebrtc 150.7871.04 drops the compromised eMudhra root from the TURN/TLS trust anchors.
- **2.30.0:** data streams v2. `ConnectOptions.clientProtocol` defaults to `DATA_STREAM_V2`. New `StreamException` subclasses break an exhaustive `when`. Region URLs must name a LiveKit Cloud host; region failover is a Cloud feature.
- **2.31.0:** opt-in `singlePeerConnection` (`/rtc/v1`; a server without it returns 404 and the client falls back), reconnect jitter, and the AES-256 `keySize` option.
- None of these releases states a minimum server version. (Release notes v2.28.0 to v2.31.0. Verified.)

### Linux: Rust `livekit` 0.12.1 to 0.12.2

- A patch release: a cancelled `Room::connect` now closes its WebSocket, plus Cloud region preparation and failover (release note `livekit/v0.12.2`. Verified). The `0.12` requirement already admits it, so `cargo update -p livekit` is enough.
- The breaking changes in `livekit-api` 0.12.0 and `livekit-token` 0.6.0 (`ServiceError` becomes `#[non_exhaustive]`, thread grants) do not reach Waddle: the Linux lockfile has neither crate, and waddle-sfu uses neither. (Verified from `apps/linux/Cargo.lock` and `server/crates/waddle-sfu/Cargo.toml`.)

## 6. Is v1.13.11 still the right target?

**Yes. v1.13.11 is still the latest stable livekit-server on 2026-12-06,** six weeks after its release on 2026-10-25. This is a longer gap than the 1 to 3 weeks between patches that #1490 observed. The 165 commits on `master` (§2.4) mean a release is probably close, but none is announced. Rules for the upgrade ticket (#1532):

1. Target v1.13.11. If a newer stable release exists when the work starts, read its notes for "ATTENTION" before taking it. Expect protocol 19 and token-room-config limit checks (#5080) in it.
2. Keep `turn.ttl_seconds: 3600` and `allow_restricted_peer_cidrs: []` as long as embedded TURN is used. Check the logs for the new `turn.ttl_seconds out of range` and CIDR-parse errors at startup. Once #1447's coturn lands, set `rtc.turn_servers[].ttl` explicitly rather than rely on the 14400 s default.
3. Move `prometheus_port` to `prometheus.port` in the chart.
4. Never deploy v1.13.8 or anything older together with Egress.
5. Client bumps stay compatible both ways (#2107 and #2108 record compatibility passes on 2026-10-31). Bump web to 2.26.2 and track-processors to 0.9.0, Android to 2.31.0, Swift to 2.20.1 (Xcode 26+) and Rust to 0.12.2.

## 7. Not verified

- Nothing was run against a LiveKit server. Compatibility claims come from release notes, merged PRs and tagged source.
- How v1.13.10's "relays to this host only to media ports" rule treats an SFU pod that advertises the node's public IP through a NodePort.
- Whether removing H.264 baseline `42001f` from the defaults affects any Waddle client's publish path.
- Minimum Redis version: the docs give none.
- A compatibility matrix for agent workers against server versions: none found.
- The Xcode version used by Waddle's Apple CI.

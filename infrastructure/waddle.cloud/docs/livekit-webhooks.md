# LiveKit webhook delivery

The SFU (`livekit` namespace) posts signed webhooks to the waddle-next server
over the in-cluster Service, not the public hostname:

```
http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook
```

Configured in `gitops/livekit-sfu/helmrelease.yaml` (`webhook.urls`).

## Why internal delivery

The previous target, `https://xmpp.waddle.social/api/v1/livekit/webhook`,
hairpinned through the public gateway, which answered 403 before the signed
handler ran. `xmpp.waddle.social` has HTTPRoutes again
(`gitops/waddle-next/httproute-xmpp.yaml`, and the operator's per-tenant
routes), and they forward every path, so the webhook path is reachable from
outside the cluster. The shared SFU still delivers internally: that keeps its
deliveries off the public path and outside the [outside rate limit](#rate-limits).
The server authenticates the delivery itself (signature check, 401 on a bad signature), so
plain HTTP inside the cluster is acceptable. See issue #1616.

During the v1.13.11 rollout (2026-12-08, 19:18 UTC), the shared SFU logged
four webhook responses with HTTP 421. The server's tenant-routing
middleware rejected the internal Service hostname before the signed webhook
handler ran. LiveKit's dispatch-success metric counts a response, not
successful application; use the logged HTTP status and server receipt metric.

The callback is deployment-scoped, not tenant-Host scoped. Its existing
signature and verified call-binding/room ownership determine the tenant;
normal tenant-addressed routes still require a recognized Host. The callback
remains behind the application admission gate and the limits below.

## Tenants

Each SFU signs with a unique key name. The server uses the JWT issuer
to select the secret and verifies the signature and body hash before
reading any room name. For the shared SFU, the server's ExternalSecret
projects `LIVEKIT_WEBHOOK_KEY` and `LIVEKIT_WEBHOOK_SECRET` from the
same Infisical keys as the chart. Confirm both have synced before upgrading.
A verified roomless event returns HTTP 200 with no tenant effects. Each
addressed delivery uses the owning tenant's ledger and must match the
call's bound SFU. See [Webhook routing](../../../docs/operations/tenant-calls.md#webhook-routing).

## Dedicated SFUs

Configure the dedicated SFU with its own key. The server's `calls.sfu`
uses `apiKey` and `apiSecretFile` unless `webhookApiKey` and
`webhookSecretFile` name a separate signing pair.

```yaml
livekit:
  keys:
    APIa1b2c3: <value of the tenant's livekit-api-secret file>
webhook:
  api_key: APIa1b2c3
  urls:
    - http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook
```

An unknown issuer, invalid signature or foreign room returns HTTP 401.
These count as `unknown_key`, `signature_failed` and `foreign_room` respectively. If the dedicated SFU sits in another namespace,
give it the same egress allowance as below.

A dedicated SFU in this cluster should use the Service URL above. One outside
the cluster has to post to the public hostname
(`https://<tenant host>/api/v1/livekit/webhook`), and those deliveries are
rate-limited per source address as described next.

## Rate limits

The server limits deliveries before it looks up a signing key, verifies a
signature or resolves a tenant
(`server/crates/waddle-server/src/server/routes/webhook_ingress.rs`). The
per-source limit and both per-second limits are decided from request headers
alone, before any of the body is read. An outside delivery that passes them
has its body read next (at most 64 KiB, for at most 2 s) and then waits up to
250 ms for one of the 32 slots, so the refusals for a late body, an oversized
body and a missing slot come after that reading and waiting.

| Delivery | Limits | Refusal |
|---|---|---|
| No `X-Forwarded-For` header: sent straight to the Service | 512 started per second and 32 in progress, for all such deliveries together | `429`, `outcome="retryable_failure"` |
| `X-Forwarded-For` present: forwarded by the gateway | Per source: 50 per second, burst 100. All sources together: 256 started per second; 32 in progress, with up to 250 ms queueing for a slot. Body within 2 s and 64 KiB | See below |

Refusals of an outside delivery, in the order they are decided:

| Cause | Status | `outcome` | LiveKit retries |
|---|---|---|---|
| Source over its allowance | `429` | `rate_limited` | yes |
| Malformed `Authorization` header | `401` | `signature_failed` | no |
| Outside sources together over 256 per second | `429` | `rate_limited` | yes |
| Body not complete within 2 s | `429` | `rate_limited` | yes |
| Body over 64 KiB | `413` | `decode_failed` | no |
| Body could not be read (connection broke) | `503` | `retryable_failure` | yes |
| No slot within 250 ms | `429` | `rate_limited` | yes |

A late body gets `429` because that is the only status below 500 LiveKit
retries: an SFU whose body stalled once keeps its four further attempts. An
oversized body gets `413`, since sending it again cannot help, and counts as
`decode_failed` (the body was never decoded), which raises
`LiveKitWebhookRejections`: a real SFU producing such bodies is losing events
and the 64 KiB bound needs raising.

A refusal carries `tenant="unknown"`, `sfu="unknown"` and `event="unknown"`,
because nothing in the request has been verified. The server does not log
refused requests; use the gateway's access logs to find a source. The
`LiveKitWebhookRateLimited` alert fires once `rate_limited` refusals have
continued for five minutes. The rule looks back two minutes, so a single
refusal, or a burst that the sender retried and that lasted under about three
minutes, clears before it fires. No
`Retry-After` header is sent: LiveKit's client would use it in place of its
exponential backoff.

### How a delivery is classified, and what that trusts

The Cilium Gateway's Envoy appends the address of the connection it accepted
to `X-Forwarded-For`. In Cilium v1.19.1 the gateway's connection manager sets
`UseRemoteAddress: true` and `SkipXffAppend: false`
([`envoy_http_connection_manager.go:45-46`](https://github.com/cilium/cilium/blob/v1.19.1/operator/pkg/model/translation/envoy_http_connection_manager.go#L45-L46)),
and `XffNumTrustedHops` only when it is configured
([`envoy_listener.go:292-293`](https://github.com/cilium/cilium/blob/v1.19.1/operator/pkg/model/translation/envoy_listener.go#L292-L293));
this deployment does not configure it. Cilium's L7 policy proxy, which is not
the gateway, sets `SkipXffAppend: true`
([`xds_server.go:395-396`](https://github.com/cilium/cilium/blob/v1.19.1/pkg/envoy/xds_server.go#L395-L396)),
so an L7 network policy on the server would not make in-cluster deliveries
look forwarded.
A sender that comes through the gateway cannot remove that element or choose
it. A request sent straight to the Service has no such header. The server
takes the last element of the last `X-Forwarded-For` header as the source, and
ignores everything the sender wrote before it, including bytes that are not
text. An IPv6 source is its /64. A forwarded request whose last element is not
an address shares one "unattributed" allowance.

This is a limit on traffic from outside the cluster, and it trusts the cluster
network:

- Anything inside the cluster can reach port 3000 directly and is held only to
  the 512/32 ceiling, as before. It can also write its own `X-Forwarded-For`,
  and so spend a chosen source's allowance or the outside budget. It cannot
  get past signature verification either way.
- The port must not be exposed outside the cluster except through a proxy that
  appends `X-Forwarded-For`. The operator's Service is `ClusterIP`. Behind an
  ingress that does not append the header, outside deliveries are classified
  as in-cluster and share the 512/32 ceiling with the shared SFU, which is the
  behaviour before this limit existed.
- If a load balancer or CDN in front of the gateway hides the client address,
  all outside senders share one source allowance.
- A delivery from inside the cluster to the public hostname comes through the
  gateway and counts as outside.
- The state is per server pod. With N replicas behind the gateway a source can
  send up to N times the per-source figures. This deployment runs one replica.
- At most 4096 sources are remembered. A source is remembered until it has
  earned back what it spent: 20 ms after a single request, 2 s after a full
  burst. A source's allowance is spent before its `Authorization` header is
  looked at, so any request from a new address takes an entry. When the table
  is full, sources that have earned everything back are evicted to make room.
  Only while 4096 sources are all still spending is a further source not
  limited individually, just by the outside budget. Keeping the table in that
  state takes about 4096 x 50 = 200,000 requests per second spread over 4096
  addresses (or IPv6 /64s). The eviction pass runs once per 256 per-source
  decisions, and also on the first new source once 20 ms (one refill) have
  passed since the last pass, so a table whose sources have all earned
  everything back is cleared before a new source is admitted. After a pass
  that found every source still spending, new sources go untracked until the
  next pass: at most 20 ms or 255 decisions later.
- Well before that, a flood from enough addresses to send 256 requests per
  second with a well-formed `Authorization` header (six addresses at their
  sustained rate) fills the outside budget and starves dedicated SFUs that
  deliver from outside. Neither flood can touch in-cluster deliveries.

### Where the numbers come from

LiveKit v1.13.11 pins `github.com/livekit/protocol` at `46332a036e25`. Its
[`NewDefaultNotifier`](https://github.com/livekit/protocol/blob/46332a036e25/webhook/notifier.go)
builds one
[`ResourceURLNotifier`](https://github.com/livekit/protocol/blob/46332a036e25/webhook/resource_url_notifier.go)
per URL with the defaults of
[go-retryablehttp v0.7.8](https://github.com/hashicorp/go-retryablehttp/blob/v0.7.8/client.go):

- Five attempts per event: the first, then retries after 1, 2, 4 and 8
  seconds (at 0, 1, 3, 7 and 15 s), with no jitter. A connection error, `429`
  or `5xx` other than `501` is retried. After the fifth failure the event is
  dropped. There is no request timeout.
- One worker per resource
  ([`EventKey`](https://github.com/livekit/protocol/blob/46332a036e25/webhook/notifier.go):
  the egress or ingress ID, otherwise the room name), so one room has one
  delivery in flight and a retrying delivery holds back that room's later
  events. A queued event is dropped if it waited more than 30 s or the room's
  queue holds 200.

So the most one SFU sends at once is one request per active room, and the
worst case is every room retrying in step, for example after the server
restarts. Against a bucket of burst *b* refilling at *r* per second, the five
attempts admit *b* + min(*b*, *r*) + min(*b*, 2*r*) + min(*b*, 4*r*) +
min(*b*, 8*r*) rooms. With *b* = 100 and *r* = 50 that is 450 rooms recovered
with no event lost; five SFUs recovering 100 rooms each also lose none within
the 256 per second outside budget (both cases are tests in
`server/crates/waddle-server/tests/it/livekit_webhook_ingress.rs`).

The sustained rate of 50 per second is set against an estimate, not a
measurement: LiveKit sends about eight events per participant session (joined,
left, and a published and unpublished event per track), so 1000 participants
with ten-minute sessions produce about 13 per second, and a single large room
is bounded by its one-at-a-time queue. 256 per second for all outside sources
is five SFUs at that sustained rate.

Those figures, and the two tests, count deliveries started. They leave out
the wait for a slot. Deliveries in progress are bounded separately at 32, and
because LiveKit's retries are not jittered a recovering SFU's requests arrive
together. An outside delivery's body is read first, so a slow sender holds no
slot, and it then waits up to 250 ms for a slot. How large a simultaneous
burst clears in that time depends on how long the server takes to apply a
delivery, which has not been measured in production; a delivery that finds no
slot gets `429` and LiveKit's next attempt, which also spends one more of the
source's allowance.

Recheck the numbers against production once dedicated SFUs deliver from
outside (issue #1556).

## Network policy

The SFU is default-deny ([the chart's policy](livekit-network-policy.md)). Egress allows
TCP 3000 only to pods in `waddle-next` labelled
`app.kubernetes.io/name=waddle-server` and `app.kubernetes.io/instance=waddle`
(the operator's selector labels, the same ones the Service selects). The server
pods have no ingress restriction: the operator only creates a NetworkPolicy when
`clustering.enabled` is true, and it is false here.

The chart takes the egress selector from the webhook URL. If the WaddleServer is
renamed, update the URL.

## Verify

After Flux applies the change and a test call is placed:

- `waddle_call_webhook_events_total{outcome="received"}` increases.
- The `LiveKitWebhookSilent` alert (if present in your rules) stays quiet.
- Server logs show `LiveKit webhook accepted` lines carrying the call ID,
  followed by an applied participant departure or room finish for that call.
- No `decode_failed` events for that call.
- LiveKit v1.13.11 logs the HTTP response status; require a 2xx response and
  the matching server receipt. A 421 indicates tenant-Host rejection; a
  403/timeout points at the egress rule or URL, a 401 indicates failed
  webhook authentication, and a 429 a [rate limit](#rate-limits). Do not treat dispatch-success alone as acceptance.

## Rollback

Revert the change that introduced this file. There is no state to unwind.

waddle-next is the only webhook target; adding another server is a separate
decision.

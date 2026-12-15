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

The server limits deliveries from request headers alone, before it reads the
body, looks up a signing key or resolves a tenant
(`server/crates/waddle-server/src/server/routes/webhook_ingress.rs`).

| Delivery | Limits | Refusal |
|---|---|---|
| No `X-Forwarded-For` header: sent straight to the Service | 512 started per second and 32 in progress, for all such deliveries together | `429`, `outcome="retryable_failure"` |
| `X-Forwarded-For` present: forwarded by the gateway | Per source: 50 per second, burst 100. All sources together: 256 started per second; 32 in progress, with up to 250 ms queueing for a slot. Body within 2 s and 64 KiB | `429`, `outcome="rate_limited"`. A late body gets `408` and an oversized one `413`, both `outcome="signature_failed"` |

A refusal carries `tenant="unknown"`, `sfu="unknown"` and `event="unknown"`,
because nothing in the request has been verified. The server does not log
refused requests; use the gateway's access logs to find a source. The
`LiveKitWebhookRateLimited` alert fires on any `rate_limited` refusal. No
`Retry-After` header is sent: LiveKit's client would use it in place of its
exponential backoff.

### How a delivery is classified, and what that trusts

The Cilium Gateway's Envoy appends the address of the connection it accepted
to `X-Forwarded-For` (`use_remote_address: true`, `skip_xff_append: false`,
no trusted hops, in Cilium v1.19.1's
[`envoy_http_connection_manager.go`](https://github.com/cilium/cilium/blob/v1.19.1/operator/pkg/model/translation/envoy_http_connection_manager.go)).
A sender that comes through the gateway cannot remove that element or choose
it. A request sent straight to the Service has no such header. The server
takes the last element of the last `X-Forwarded-For` header as the source, and
ignores everything the sender wrote before it. An IPv6 source is its /64. A
forwarded request whose last element is not an address shares one
"unattributed" allowance.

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
- At most 4096 sources are remembered, and a source is forgotten once its
  allowance is full again (2 s idle). While 4096 sources are active at once, a
  further source is not limited individually, only by the outside budget. A
  flood from that many addresses can therefore fill the outside budget and
  starve dedicated SFUs that deliver from outside; it still cannot touch
  in-cluster deliveries.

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

Those figures count deliveries started. Deliveries in progress are bounded
separately at 32, and because LiveKit's retries are not jittered a recovering
SFU's requests arrive together. An outside delivery's body is read first, so
a slow sender holds no slot, and it then waits up to 250 ms for a slot. How
large a simultaneous burst clears in that time depends on how long the server
takes to apply a delivery, which has not been measured in production; a
delivery that finds no slot gets `429` and LiveKit's next attempt.

Recheck the numbers against production once dedicated SFUs deliver from
outside (issue #1556).

## Network policy

The SFU is default-deny (`gitops/livekit-sfu/networkpolicy.yaml`). Egress allows
TCP 3000 only to pods in `waddle-next` labelled
`app.kubernetes.io/name=waddle-server` and `app.kubernetes.io/instance=waddle`
(the operator's selector labels, the same ones the Service selects). The server
pods have no ingress restriction: the operator only creates a NetworkPolicy when
`clustering.enabled` is true, and it is false here.

If the WaddleServer is renamed, update both the URL and the egress selector.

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

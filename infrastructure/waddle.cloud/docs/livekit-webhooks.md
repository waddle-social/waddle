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
handler ran. `xmpp.waddle.social` currently has no HTTPRoute at all. The server
authenticates the delivery itself (signature check, 401 on a bad signature), so
plain HTTP inside the cluster is acceptable. See issue #1616.

During the v1.13.11 rollout (2026-12-08, 19:18 UTC), the shared SFU logged
four webhook responses with HTTP 421. The server's tenant-routing
middleware rejected the internal Service hostname before the signed webhook
handler ran. LiveKit's dispatch-success metric counts a response, not
successful application; use the logged HTTP status and server receipt metric.

The callback is deployment-scoped, not tenant-Host scoped. Its existing
signature and verified call-binding/room ownership determine the tenant;
normal tenant-addressed routes still require a recognized Host. The callback
remains behind the application admission gate and ingress budget.

## Tenants

The shared SFU and its webhook key serve every tenant without its own SFU, and
this endpoint receives all webhooks, dedicated SFUs' included. The server routes each delivery to its tenant by room name
and deduplicates it in that tenant's own ledger; a room of no served tenant is
acknowledged with 200 and counted as
`waddle_call_webhook_events_total{outcome="unknown_tenant"}`. See
`docs/operations/tenant-calls.md` ("Webhook routing").

## Dedicated SFUs

A tenant with its own SFU (`calls.sfu` in its manifest, see
`docs/operations/tenant-calls.md`) posts to the same URL with its own key; the
server picks the secret by the tenant of the room, so no per-tenant endpoint is
needed. In that SFU's helm values:

```yaml
livekit:
  keys:
    APIa1b2c3: <value of the tenant's livekit-api-secret file>
webhook:
  api_key: APIa1b2c3
  urls:
    - http://waddle.waddle-next.svc.cluster.local:3000/api/v1/livekit/webhook
```

A delivery signed with the wrong key for its room's tenant (the shared key for
a dedicated tenant's room, or the reverse) is a 401 counted as
`outcome="signature_failed"`. If the dedicated SFU sits in another namespace,
give it the same egress allowance as below.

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
  403/timeout points at the egress rule or URL, and a 401 indicates failed
  webhook authentication. Do not treat dispatch-success alone as acceptance.

## Rollback

Revert the change that introduced this file. There is no state to unwind.

waddle-next is the only webhook target; adding another server is a separate
decision.

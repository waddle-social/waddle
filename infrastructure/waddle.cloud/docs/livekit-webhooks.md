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

# Per-tenant APNs and FCM credentials

A branded app is notified through its own tenant's Apple Developer team and
Firebase project. Each tenant's `push` block names them:

```json
{
  "tenantId": "a.example",
  "push": {
    "apns": {
      "keyFile": "/var/run/tenant-secrets/a.example/apns.p8",
      "teamId": "TEAMA00000",
      "keyId": "KEYA000000",
      "bundleId": "social.a.app"
    },
    "fcm": {
      "serviceAccountFile": "/var/run/tenant-secrets/a.example/fcm.json",
      "projectId": "a-example",
      "appId": "social.a.app.android"
    }
  }
}
```

- Every secret file must be an absolute path that, after resolving links, lies
  under `<WADDLE_TENANT_SECRETS_DIR>/<tenant id>/` (see
  [tenant-extension-config.md](tenant-extension-config.md)).
- A delivery uses the credentials of the recipient's own tenant. `bundleId`
  is the APNs topic (and `<bundleId>.voip` the PushKit topic) and `appId` the
  Android application id: a node registered for another app is refused before
  anything is unsealed or sent (`apns-topic-mismatch`, `fcm-app-id-mismatch`).
- A tenant without credentials for a platform has no delivery on it: devices
  record `apns-not-configured` / `fcm-not-configured` with a diagnostic naming
  the tenant, and the warning log carries `credential_source=none|tenant`.
  The deployment's credentials are never used for it.
- The default tenant keeps the deployment's `WADDLE_APNS_*` and
  `WADDLE_FCM_*` environment unless its own manifest has a `push` block, which
  then replaces it.
- An invalid identifier, a path outside the tenant's directory or an
  unreadable key leaves only that platform of that tenant without delivery
  (warning `provider_credentials_unusable`); the manifest and other tenants
  are unaffected. Loaded keys are kept until the tenant's `push` block
  changes; a failed load is retried on the next delivery.
- The XMPP surface is unchanged: XEP-0357 does not define how a Push Service
  reaches its provider.

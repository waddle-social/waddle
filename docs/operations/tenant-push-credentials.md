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

## On a cluster: `WaddleTenant.spec.secretRef`

Tenants of a cluster are `WaddleTenant` CRs; the operator renders each one's
manifest (including `push`) and runs one `WaddleServer` pod for all of them.
The secret files reach that pod through `spec.secretRef`:

```yaml
apiVersion: waddle.social/v1alpha1
kind: WaddleTenant
metadata:
  name: a-example
  namespace: waddle-next
spec:
  serverRef:
    name: waddle
  tenantId: a.example
  owners: [alice]
  secretRef:
    name: a-example-secrets        # a Secret in the same namespace
  push:
    apns:
      keyFile: /etc/waddle/tenant-secrets/a.example/apns.p8
      teamId: TEAMA00000
      keyId: KEYA000000
      bundleId: social.a.app
    fcm:
      serviceAccountFile: /etc/waddle/tenant-secrets/a.example/fcm.json
      projectId: a-example
      appId: social.a.app.android
```

How it works:

- `secretRef.name` names a Secret **in the tenant's namespace**, which is the
  `WaddleServer`'s namespace too. There is no cross-namespace reference.
- The operator sets `WADDLE_TENANT_SECRETS_DIR=/etc/waddle/tenant-secrets` on
  the server and mounts each tenant's Secret as its own read-only volume at
  `/etc/waddle/tenant-secrets/<tenantId>/` (mode `0440`, group-readable through
  the pod's `fsGroup: 1000`; no `subPath`, so kubelet refreshes the files in
  place). Every key of the Secret is a file of that directory. Tenants without
  a `secretRef` get no volume.
- With a `secretRef`, each `push` file must be
  `/etc/waddle/tenant-secrets/<tenantId>/<key>`, with `<key>` one plain file
  name. The CRD and the operator refuse anything else (`InvalidSecretRef`); the
  operator also checks it against the tenant's `tenantId` (a rule the CRD's CEL
  cannot express, because a field cannot see its siblings). Without a
  `secretRef` nothing is mounted and the paths stay the deployment's own
  business.
- The operator mounts the Secret by name and never copies a value into a CR,
  the manifest, an event or a log. It does read the Secret's **key names**
  (never values) to report `SecretsReady` on the tenant: `False` with reason
  `SecretNotFound` or `SecretKeysMissing` (and a Warning event) when the Secret
  is absent or lacks a file `push`, `calls.sfu` or the extension modules name.
  The pod mounts the volume as optional, so a missing Secret never holds the
  server pod back; the tenant just has no credentials for that feature, which
  the server reports as `provider_credentials_unusable`.
- One Secret backs one tenant. A second tenant naming the same Secret is not
  mounted (`SecretRefRefused`), so a tenant cannot read another's credentials
  through a shared Secret. Anyone who can create or edit `WaddleTenant`s in the
  namespace can name any Secret of the namespace, so grant that right as you
  would grant read access to its Secrets.
- Adding, removing or re-pointing a `secretRef` changes the Deployment's pod
  template (volumes, plus the `waddle.social/tenant-secrets-checksum`
  annotation), so the server rolls. Tenant edits reconcile the `WaddleServer`
  because the operator watches `WaddleTenant`s.

### Set up

1. Create the Secret (or sync it with External Secrets) with one key per file:

   ```sh
   kubectl -n waddle-next create secret generic a-example-secrets \
     --from-file=apns.p8=./AuthKey_KEYA000000.p8 \
     --from-file=fcm.json=./a-example-firebase.json
   ```

2. Add `secretRef` and `push` to the `WaddleTenant`, as above, and apply it.
3. Wait for the rollout (`kubectl -n waddle-next rollout status
   deployment/waddle`) and check the tenant: `kubectl -n waddle-next get wt
   a-example -o jsonpath='{.status.conditions[?(@.type=="SecretsReady")]}'`
   must be `True`.

### Rotate a credential

Update the Secret's key (`kubectl create secret ... --dry-run=client -o yaml |
kubectl apply -f -`, or your External Secrets store). Kubelet refreshes the
mounted files within about a minute and a half, with no restart. The server
reads the files when it builds its tenant routing table and keeps a loaded key
until the tenant's `push` block changes, so it does not notice the new file by
itself. Pick up the new key with either:

- `kubectl -n waddle-next rollout restart deployment/waddle` (reliable), or
- once kubelet has refreshed the files, any change to the tenant's manifest
  (for example a `push.apns.keyId` change for a new key id), which reloads the
  tenants in place. A no-op edit does not change the manifest and reloads
  nothing.

Replacing the Secret under a new name instead (`secretRef.name` changes) rolls
the Deployment by itself.

# Per-tenant extension configuration

Each tenant runs its own instance of every plugin its manifest enables
(`extensions.enabledPlugins`). The deployment catalog
(`WADDLE_EXTENSIONS_JSON`) supplies the artifact, capability grants and
limits. A tenant's configuration and secrets come from its own manifest only:

```json
{
  "tenantId": "a.example",
  "extensions": {
    "enabledPlugins": ["github-bot"],
    "modules": {
      "github-bot": {
        "config": { "org": "a-example" },
        "configSecretFiles": { "api_token": "/var/run/tenant-secrets/a.example/api-token" },
        "providerRoomGrants": ["general@muc.a.example"],
        "providerWebhooks": {
          "github": { "secretFile": "/var/run/tenant-secrets/a.example/github-webhook" }
        }
      }
    }
  }
}
```

- `config` and `configSecretFiles` replace the catalog module's values for
  this tenant. The catalog's `config` and `config_secret_files` are never
  given to a tenant that has a manifest; the default tenant without a
  manifest keeps running the catalog as configured.
- `providerRoomGrants` lists the rooms this tenant's provider webhooks may
  post into. Each must be a bare room JID on the tenant's own MUC domain; one
  on any other domain gives the tenant no extension runtime (load failed)
  while other tenants are unaffected. The catalog's `provider_room_grants`
  are never given to a tenant that has a manifest, so a tenant naming none
  has no room a webhook may post into.
- `providerWebhooks.<provider>.secretFile` is the HMAC-SHA256 secret for
  `POST /webhooks/providers/<provider>/<plugin>` delivered to this tenant's
  host. `eventHeader`, `deliveryHeader`, `signatureHeader` and
  `signaturePrefix` override the defaults. A delivery signed with another
  tenant's secret fails with 401; a tenant with no webhook configured answers
  503. The `WADDLE_PROVIDER_*_WEBHOOK_*` environment applies only to the
  default tenant without a manifest.
- Every secret file must be an absolute path that, after resolving links,
  lies under `<WADDLE_TENANT_SECRETS_DIR>/<tenant id>/`. Without
  `WADDLE_TENANT_SECRETS_DIR` a manifest may name no secret file. A tenant
  that names a path outside its directory, or an unreadable or empty file,
  gets no extension runtime (`xmpp.tenancy.extensions.disabled`, load failed)
  while other tenants are unaffected.
- A change to a tenant's `modules` rebuilds that tenant's runtime on the next
  manifest reload; secret file contents are read when the runtime is built,
  so rotate a secret by changing the manifest or restarting the pod.
- `modules` keys for plugins the tenant does not enable are ignored; a key
  that is not a valid plugin id disables the tenant's extensions.

## Enabling the GitHub webhook for a tenant

`POST /webhooks/providers/github/github` answers 503 until the tenant has the
`github` plugin loaded and a webhook secret bound to it. On waddle-next, for a
tenant `<id>`:

1. Make sure the server's catalog (`WaddleServer.spec.extensions.modules`)
   carries `github`; its digest is `WADDLE_NEXT_EXT_GITHUB_DIGEST` in the
   `waddle-next-server-image` ConfigMap, written by the server pipeline.
2. Create the secret item key. Add a Secret in the tenant's namespace (an
   `ExternalSecret` such as `waddle-social-tenant-secrets-external-secret.yaml`)
   holding the webhook secret under the key `github-webhook`; the key name is
   the file name.
3. Point the tenant at it with `spec.secretRef.name`. The operator mounts the
   Secret at `/etc/waddle/tenant-secrets/<id>/`. Adding a `secretRef` changes
   the pod template, so the server pod rolls once.
4. In the tenant's `spec.extensions`, add `github` to `enabledPlugins` and
   define `modules.github`: `config.admins`, `providerRoomGrants` (rooms on
   `muc.<id>`) and `providerWebhooks.github.secretFile:
   /etc/waddle/tenant-secrets/<id>/github-webhook` with the GitHub header
   names (`x-github-event`, `x-github-delivery`, `x-hub-signature-256`,
   `sha256=`).
5. In the GitHub App's settings set the webhook URL to
   `https://xmpp.waddle.social/webhooks/providers/github/github` (the host
   serving the tenant) and the same secret.

Rotate the secret by updating the 1Password item, letting the ExternalSecret
sync, and restarting the server pod (`kubectl -n waddle-next rollout restart` on the WaddleServer's Deployment),
because secret files are read when the tenant runtime is built. A bad
`providerRoomGrants` domain or an unreadable secret file disables the tenant's
whole extension runtime, ai-chatbot and jev-judgments included.

# Waddle Kubernetes Operator (`waddle-operator`)

Kubernetes operator and `WaddleServer` / `WaddleTenant` (`waddle.social/v1alpha1`) CustomResourceDefinitions for deploying and reconciling multi-tenant Waddle XMPP servers cleanly on Kubernetes.

## Design Boundaries

- **Pluggable storage & authorization backends**:
  - **Storage (`spec.storage`)**:
    - **`Turso`**: Local per-tenant Turso/libSQL databases on PVC/emptyDir (`WADDLE_STORAGE=tenant-turso`, single-writer `replicas <= 1` and `updateStrategy: Recreate` enforced by CEL; zero CNPG cluster required).
    - **`Postgres`**: CloudNativePG (`postgresql.cnpg.io/v1` `Cluster`) or `External` `Secret` (+ optional `Service`), including Waddle's `restrictedRuntime` (`sslmode=verify-full` + `handoff.json`).
  - **Authorization (`spec.authz`)**:
    - **`OpenFga`**: Observes a same-namespace OpenFGA `Service` + `EndpointSlice` and optional `authSecretRef` (`WADDLE_AUTHZ_BACKEND=openfga`).
    - **`SpiceDb`**: AuthZed SpiceDB Operator (`authzed.com/v1alpha1` `SpiceDBCluster`) with automatic `WADDLE_SPICEDB_INSECURE` detection from `tlsSecretName` and `EndpointSlice` readiness verification, or `External` endpoint.
  - **Broker & Extensions (`spec.broker`, `spec.extensions`)**: Optional credential custody broker with Scaleway Key Manager / Vault / Local KMS and the server extensions runtime. `spec.extensions.modules` is the extension catalog: each module is a digest-pinned OCI artifact (`registry` + `sha256:` `digest`, as in the Helm chart's `extensions.modules`) with its namespace, `config`, `capabilityGrants`, `allowedHttpOrigins`, `providerRoomGrants`, `roomObservation` and `runtimeLimits`. The operator renders it into `WADDLE_EXTENSIONS_JSON` (with `cacheDir` defaulting to `<persistence.mountPath>/extensions`); the server pulls and verifies each artifact into the cache itself, so the pod gets no extra volumes or init containers. Tenants enable a module by its `name` in `spec.extensions.enabledPlugins`.
- **`WaddleTenant` multi-tenancy**: Watches `WaddleTenant` (`wt`) resources alongside `WaddleServer`, waits for the referenced `WaddleServer` to reach `Ready`, idempotently provisions the tenant's OpenFGA store (`waddle-tenant-<tenantId>`) and canonical Waddle authorization model, reconciles `waddle-tenant-<cr-name>` + `<server>-tenants` ConfigMaps mounted at `/etc/waddle/tenants`, and cleans up via `waddle.social/tenant-cleanup` finalizer on deletion. See [Tenant lifecycle](#tenant-lifecycle).
- **`Pending` gate**: Before creating any `Deployment`, `Service`, or `PVC`, `WaddleServer` enters and remains in `Pending` until required storage and authorization dependencies (and any required CRDs) exist and satisfy health readiness (missing CRDs surface cleanly as `CrdNotInstalled` without failing the controller).
- **Non-regressing runtime safety**: Once a live `Deployment` exists (`Reconciling`, `Ready`, `Degraded`), dependency outages, post-admission invalid spec edits, or rollout stalls transition cleanly to `Degraded` — never deleting workloads or regressing back to `Pending` or `Failed`.
- **Secrets management**:
  - **Production default (`ExternalSecrets`)**: Uses External Secrets Operator (`external-secrets.io/v1` preferred, falling back to `v1beta1`), consuming either a pre-existing `ExternalSecret` or an operator-managed `ExternalSecret` (with explicit `--allowed-cluster-secret-stores` policy allowlist).
  - **Opt-in dev quickstart (`Yolo`)**: Requires `--enable-yolo-mode=true` on the controller and strictly enforces single-node safety (`replicas <= 1` and `clustering.enabled: false`). Missing cryptographic keys (`WADDLE_SESSION_KEY`, `WADDLE_OCCUPANT_ID_SECRET`, `WADDLE_DEPLOYMENT_UUID`) are generated once with CSPRNG using `Create` / `409 Conflict` re-read CAS and never rotated or overwritten once present.

## Lifecycle State Machine

Lifecycle transitions are split into two layers inside `crates/waddle-operator-fsm`:

1. Compile-time typestate graph (`StateMachine<S>` + `CanTransitionTo<Next>`), statically forbidding illegal jumps such as `Ready -> Pending` or `Terminating -> *`.
2. Pure convergent `evaluate(from_phase, &ObservedWorld)` producing `(to_phase, commands, conditions, requeue)` with preserved `lastTransitionTime` values.

```mermaid
stateDiagram-v2
    [*] --> Initializing
    Initializing --> Pending: Spec/policy valid
    Initializing --> Failed: Invalid spec/policy (no Deployment)

    Pending --> Provisioning: Postgres + SpiceDB ready, secrets missing/drifted
    Pending --> Reconciling: Postgres + SpiceDB + Secrets ready
    Pending --> Failed: Invalid spec/policy (no Deployment)

    Provisioning --> Reconciling: Secrets ready
    Provisioning --> Pending: Dependency lost pre-Deployment
    Provisioning --> Failed: Policy/spec invalid pre-Deployment

    Reconciling --> Ready: Workload Available & deps/secrets healthy
    Reconciling --> Pending: Deps/secrets lost pre-Deployment
    Reconciling --> Degraded: DeadlineExceeded / DegradedReplicas / live outage

    Ready --> Degraded: Outage, invalid edit, or degraded replicas
    Ready --> Reconciling: Workload drift or secret rotation

    Degraded --> Reconciling: Recovered with workload drift
    Degraded --> Ready: Recovered & Available

    Failed --> Pending: Spec/policy fixed

    Initializing --> Terminating
    Pending --> Terminating
    Provisioning --> Terminating
    Reconciling --> Terminating
    Ready --> Terminating
    Degraded --> Terminating
    Failed --> Terminating
```

## Tenant lifecycle

Every tenant of a server must stay isolated while others are added, changed or deleted.

- **Immutable identity**: `spec.tenantId` and `spec.serverRef` cannot change (CEL `self == oldSelf`). Create a new `WaddleTenant` to move or rename a tenant.
- **Server parity**: the operator validates every projected field with the rules the server applies when it loads `/etc/waddle/tenants` (canonical IDNA domains for `tenantId` and hostnames, canonical bare JIDs for `admins` (at least one, no duplicates, no resource, none at the tenant's `muc.`/`spaces.` service domain; an entry at a sibling tenant's domain is a co-hosted admin, and the `AdminsResolved` status condition is `False`/`UnresolvedAdminHome` for an entry at a domain no tenant of the server has), bare origins for `corsOrigins`, complete providers with non-empty claim names). The server refuses a whole reload when one manifest is invalid, so an invalid tenant is never projected. `tests/manifest_parity.rs` projects the production tenants and checks them against the server's rules; `tests/fixtures/tenant-manifests/` holds the resulting manifests for the server's own tests.
- **Claims**: a tenant claims its `tenantId`, the component domains the server derives from it (`muc.`, `spaces.`, `upload.`, `push.`, `community.`, `extensions.`, `calls.`) and its hostnames. No two tenants of one server share a claim: the tenant already projecting a name keeps it, otherwise the older `WaddleTenant` wins. The other tenant is `Degraded` (`TenantIdConflict` or `HostnameConflict`): a new tenant is not projected, and a serving tenant whose edit adds a contested name keeps serving its last admitted projection. `<server>-tenants` arbitrates once more when it is rebuilt (oldest first, overlapping manifests left out), so concurrent admissions can never hand the server two manifests sharing a name.
- **Projection**: `<server>-tenants` is rebuilt on every reconcile from the projection ConfigMaps of the server's live tenants. Keys without a live owner are removed. A live tenant leaves only through an explicit withdrawal (its projection ConfigMap emptied of its manifest key); while a live tenant has no projection ConfigMap at all (before this operator version reconciles it, or after an out-of-band delete), the manifest the server already serves stands in for it, both in the rebuild and in claim arbitration. `federation.peers` and `federation.trustedHomes` are projected unchanged; peers name other tenants and trusted homes name remote domains, so neither is a claim. A tenant whose spec becomes invalid keeps serving its last admitted projection while it reports `SpecValid=False`.
- **Declared rooms** (`spec.rooms`): each entry has an `id` (the room localpart at `muc.<tenantId>`, a canonical localpart), an optional `name` and `description`, a `kind` (`text`, the default, or `announcement`), `default` (at most one room; members join it automatically) and `posting` (`members`, the default, or `owners`; an `announcement` room is always `owners`). The list is projected as the manifest's `rooms`. The server seeds exactly these rooms (into the tenant's catalog and General Space) and keeps them immutable: admin commands, XEP-0045 owner requests and `spaces:delete` cannot delete, destroy, rename or change the description, kind or membership mode of a declared room (`not-allowed`, "This room is defined by the server configuration."); affiliations and moderation inside it still work, and admins still create and manage every other room and Space. Removing a room from the list does not delete it: it becomes an ordinary admin-managed room. A tenant without `spec.rooms` keeps the server's built-in rooms (`chat`, `announcements`, `github-actions`).
- **Ingress modes**: every reconcile removes the resources of modes other than the resolved one (Gateway listener, `Certificate`, `ReferenceGrant`, `DNSEndpoint`, `HTTPRoute`s), so a mode change never leaves stale routing behind. `Disabled` removes all of them and keeps the finalizer.
- **DNS and sign-in**: `status.dnsRecords` lists the records each hostname needs (`ExternalDns` when the operator publishes them, `Manual` otherwise, plus `_xmpp-server._tcp` SRV when S2S is enabled), `status.authRedirectUris` the redirect URIs every sign-in provider must allow, and the `DnsReady` condition explains manual steps (including XEP-0156 host-meta when the XMPP domain is not one of the hostnames).
- **OpenFGA model**: `crates/waddle-operator/openfga/authorization-model.json` is the canonical model (the JSON form of `waddle-broker`'s `openfga_authorization_model_json()`). `status.openfgaModelHash` records the hash of the model the tenant's store holds; when the canonical model's hash differs, the operator reuses the store's latest model if it is the same model and writes a new model otherwise, then projects the new model ID.
- **Deletion** (`spec.deletionPolicy`, default `Retain`):
  - `Retain` keeps the OpenFGA store and all server data and records a tombstone in the namespace's `waddle-tenant-tombstones` ConfigMap (no owner, so it outlives the tenant).
  - `Purge` deletes the OpenFGA store and writes a purge request into `<server>-tenants` as `<tenantId>.purge` (the server loads only `*.json` keys as manifests). Purge request contract: `{"apiVersion": "waddle.social/tenant-purge/v1", "tenantId", "tenantUid", "requestedAt", "scopes": ["database", "uploads", "broker"], "openfgaStoreDeleted"}`. The server acts on it only while the same snapshot has no `<tenantId>.json`, deletes the named data idempotently once per `tenantUid`, and needs no acknowledgement channel. (Server support is implemented separately.)
  - A new `WaddleTenant` with a tombstoned `tenantId` is `Degraded` (`RetainedDataExists` or `PurgePending`) and not projected. After `Retain`, `waddle.social/adopt-retained-data: "true"` adopts the retained OpenFGA store. After `Purge`, `waddle.social/confirm-purged: "<deleted tenant UID>"` (the UID is in the condition message) confirms the server purged the data; the operator deletes any store the purge could not remove and starts a fresh one. Either clears the tombstone and the purge request. A tenant being deleted keeps its claims until its deletion completes.
  - Deletion never blocks on OpenFGA: if the store cannot be deleted the tombstone records `openfgaStoreDeleted: false` (Warning event `OpenFgaPurgeFailed`). In a terminating namespace no tombstone is written.
- **Enforcement**: the server enforces `spec.quotas` per tenant (`maxConcurrentConnections`, `maxRooms`, `maxStorageBytes`, `maxInferenceSpendMicrocents`), so a tenant that sets them reports no quota condition. Per-tenant rate limits are not part of the API. A tenant that sets `spec.extensions` still reports `ExtensionPolicyEnforced=False`; that condition is a separate matter from quotas.
- **Metrics**: `waddle_operator_tenant_phase{namespace,name,tenant,phase}` is `1` for each tenant's current phase and `0` for the others.

## Workspace Layout

- `crates/waddle-operator-crd`: `WaddleServer` CRD types, domain newtypes, structural OpenAPI schema + CEL admission rules, pure spec validation, and offline CEL verification tests.
- `crates/waddle-operator-fsm`: Pure zero-I/O typestate and convergent reconciliation state machine with `proptest` invariants and `compile_fail` doctests.
- `crates/waddle-operator`: Controller runtime, capability discovery, scoped same-namespace observers, SSA/CAS executor, resource builders, `Lease`-based leader election, `/healthz` + `/readyz` + `/metrics` server, and in-process mock apiserver integration suite.
- `config/`: Generated CRD YAML (`config/crd/`), full & namespaced & ESO-only least-privilege RBAC (`config/rbac*/`), hardened controller Deployment (`config/manager/`), and sample `WaddleServer` manifests (`config/samples/`).

## CLI & Flags

```sh
# Emit CRD YAMLs
waddle-operator crd > config/crd/waddleservers.waddle.social.yaml
waddle-operator crd --kind tenant > config/crd/waddletenants.waddle.social.yaml

# Run controller (production defaults: --enable-yolo-mode=false, --leader-election=true)
waddle-operator run \
  --metrics-bind=0.0.0.0:8080 \
  --log-format=json \
  --enable-yolo-mode=false \
  --allowed-cluster-secret-stores=vault-backend
```

Important flags:

- `--namespace`: Watch only a single namespace (cluster-wide by default). Never creates an unfiltered Secret informer — owned Secrets are watched only with selector `app.kubernetes.io/managed-by=waddle-operator`.
- `--enable-yolo-mode`: Enables `spec.secrets.mode: Yolo` secret creation (default `false`). Pair `config/rbac-eso-only/` when disabled so the operator ServiceAccount has read-only `get` access on Secrets.
- `--allowed-cluster-secret-stores`: Comma-separated allowlist of `ClusterSecretStore` names usable by operator-managed `ExternalSecret` specs.

## Local Offline Verification

All checks run offline (no live cluster required) inside the Nix dev shell:

```sh
cd operator
nix develop .. -c bash -c "
  cargo fmt --all --check &&
  python3 scripts/check-rust-structure.py &&
  cargo clippy --workspace --all-targets --locked -- -D warnings &&
  cargo nextest run --workspace --all-targets --locked &&
  cargo test --doc --workspace --locked &&
  diff -u config/crd/waddleservers.waddle.social.yaml <(cargo run -p waddle-operator --locked -- crd)
"
```

The API server rejects a CRD whose CEL rules exceed the cost budget, and Flux then refuses to apply the operator. Check the generated CRDs against the same validation (needs Go; runs in CI as `Operator CRD Cost Budget`):

```sh
cd operator/tools/crd-cost-check
go run . ../../config/crd/*.yaml
```

When a rule is over budget, bound the strings and arrays it touches with `maxLength`/`maxItems`, or use `x-kubernetes-list-type: set|map` instead of a quadratic uniqueness rule.

# Multi-tenant authorization

Each tenant (XMPP domain) of a multi-tenant server (`WADDLE_TENANTS_DIR` set)
decides authorization alone: in its own store, with its own owners. No
decision about a tenant's resource is made in another tenant's store, with
another tenant's owners, or in the default tenant's store.

## Which store decides

- Every permission operation names the tenant whose store decides it:
  `ForTenant { tenant_id, message }`, or `ForResource { resource, message }`
  when the caller has the resource's address but no tenant resolver. Outside
  test builds the permission actor accepts no other form, so production code
  cannot send an operation without its tenant.
- The tenant is the tenant of the **resource**: the tenant whose MUC service
  serves the room, whose Spaces service serves the Space, or whose account
  domain the deployment object belongs to
  (`TenantHostResolver::tenant_for_resource_domain`,
  `AppState::authz_tenant_for`). It is never inferred from the account that
  asks. An owner of tenant B therefore holds nothing in tenant A's rooms.
- On a multi-tenant server an operation without a tenant fails with
  `TenantRequired`, and one for a tenant or resource no active tenant serves
  fails with `UnknownTenant`. A single-tenant server decides every operation
  in its one store.
- A privileged relation (channel or Space owner, admin or moderator; role
  manager) is written in a tenant's store only for that tenant's own
  accounts or a trusted home that is no tenant of the server. The account of
  another tenant, the default tenant's included, is a remote principal
  there, never an owner (ADR-0020 D8). The same holds at the effect: a
  session of another tenant entering a room is honoured as a member at most.

## Owners

- A tenant's owners are the `owners` of its manifest, at its account domain
  (`AppState::tenant_owner_jids`), read from the live routing table.
  `WADDLE_SERVER_OWNER_LOCALPARTS` names the owners of a single-tenant server
  only (and of the default tenant while it has no manifest).
- A Space is seeded with the owners of its Spaces service's tenant and its
  creator, under that tenant's issuance policy.
- `is_community_owner` decides for the requester's own tenant: its owners, or
  an owner affiliation on its own Spaces service.

## Backends

| Backend | Multi-tenant | How tenants are kept apart |
| --- | --- | --- |
| OpenFGA | yes | one store per tenant |
| broker local (`WADDLE_AUTHZ_BACKEND=local`) | yes | one in-memory store per tenant |
| local `permission_tuples` (fixed test account) | yes | the `tenant_id` column (migration v2) |
| SpiceDB | **no** | one store for the deployment, unscoped object ids, a shared `server:deployment` |

A multi-tenant server refuses to start with SpiceDB: attaching the
multi-tenant resolver to the permission actor fails with
`SingleTenantBackend`.

The host-grant authority (enrolled scopes, its PostgreSQL store and its
SpiceDB projection) decides for one served account domain and is
single-tenant only. A multi-tenant server does not attach it, so every room
an enrolled scope manages is refused there rather than decided with another
tenant's principals.

Rows of `permission_tuples` written before migration v2, and rows written by
SQL that names no tenant, carry the empty tenant: they belong to no tenant's
store.

/**
 * Which servers the signed-in account can administer from the Admin
 * view, and a client view that addresses every admin call to one of them.
 *
 * A co-hosted deployment serves several tenant domains from one server.
 * An account on one tenant (david@rawkode.academy) may administer
 * another (rawkode.chat): the home server advertises those domains and
 * each admin command then names its target with `tenant_domain`.
 */
import type { AdminTenantScope } from "@/lib/xmpp";

export interface AdminTargetsProbe {
  isCommunityOwner(tenantDomain?: string | null): Promise<boolean>;
  administeredTenants(): Promise<string[]>;
}

export interface AdminTargets {
  /** The account owns its own (home) server. */
  home: boolean;
  /** Other co-hosted tenant domains whose owner probe succeeded. */
  tenants: string[];
}

/**
 * Advertisement is not authority, so each advertised tenant is probed
 * with the same owner command the home server is. A failed probe drops
 * that tenant only.
 */
export async function resolveAdminTargets(client: AdminTargetsProbe): Promise<AdminTargets> {
  const [home, advertised] = await Promise.all([
    client.isCommunityOwner(),
    client.administeredTenants().catch(() => [] as string[]),
  ]);
  const unique = [...new Set(advertised.filter((domain) => domain.length > 0))];
  const probed = await Promise.all(
    unique.map(async (domain) => ((await client.isCommunityOwner(domain).catch(() => false)) ? domain : null)),
  );
  return { home, tenants: probed.filter((domain): domain is string => domain !== null) };
}

/** The tenant to open on: the home server when owned, else the first administered tenant. */
export function defaultAdminTenant(targets: AdminTargets): string | null {
  return targets.home ? null : (targets.tenants[0] ?? null);
}

/**
 * The same client with every `admin*` method addressed to `tenantDomain`
 * (`null` leaves calls on the home server). Panels keep their plain
 * `adminChannelsCreate(...)` calls and cannot forget the tenant.
 */
export function scopeAdminToTenant<T extends object>(client: T, tenantDomain: string | null): T {
  if (!tenantDomain) return client;
  return new Proxy(client, {
    get(target, prop, receiver) {
      const value = Reflect.get(target, prop, receiver) as unknown;
      if (typeof prop === "string" && prop.startsWith("admin") && typeof value === "function") {
        return (opts: AdminTenantScope = {}) =>
          (value as (opts: AdminTenantScope) => unknown).call(target, { ...opts, tenantDomain });
      }
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
}

import { ref, watch, type Ref } from "vue";
import { resolveAdminTargets, type AdminTargetsProbe } from "@/components/admin/admin-tenants";

interface AdminAccessDeps {
  client: Ref<AdminTargetsProbe | null>;
  /** True while the XMPP connection is established. */
  online: Ref<boolean>;
}

/**
 * Whether the signed-in account can open the Admin view: it owns its home
 * server or administers a co-hosted tenant. The owner probes run once per
 * connection and the answer is cached; a failed probe is retried on the
 * next reconnect. Authority stays server-side, this only decides whether
 * to show the entry point.
 */
export function useAdminAccess(deps: AdminAccessDeps) {
  const canAdmin = ref(false);
  let probed = false;
  let token = 0;

  async function probe(client: AdminTargetsProbe) {
    probed = true;
    const mine = ++token;
    try {
      const targets = await resolveAdminTargets(client);
      if (mine === token) canAdmin.value = targets.home || targets.tenants.length > 0;
    } catch {
      if (mine === token) probed = false;
    }
  }

  watch(
    [deps.client, deps.online],
    ([client, online], [prevClient, prevOnline]) => {
      if (client !== prevClient) {
        token += 1;
        probed = false;
        canAdmin.value = false;
      } else if (!online && prevOnline) {
        token += 1;
        probed = false;
      }
      if (client && online && !probed) void probe(client);
    },
    { immediate: true },
  );

  return { canAdmin };
}

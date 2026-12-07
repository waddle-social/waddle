import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
  defaultAdminTenant,
  resolveAdminTargets,
  scopeAdminToTenant,
} from "@/components/admin/admin-tenants";
import { MucAdmin, type MucAdminWasmClient } from "@/lib/xmpp/client-muc-admin";

function probe(owned: string[], advertised: string[]) {
  return {
    isCommunityOwner: mock(async (domain?: string | null) => owned.includes(domain ?? "")),
    administeredTenants: mock(async () => advertised),
  };
}

describe("resolveAdminTargets", () => {
  test("a remote admin who owns no home server still reaches the admin view", async () => {
    const client = probe(["rawkode.chat"], ["rawkode.chat"]);
    const targets = await resolveAdminTargets(client);
    expect(targets).toEqual({ home: false, tenants: ["rawkode.chat"] });
    expect(defaultAdminTenant(targets)).toBe("rawkode.chat");
    expect(client.isCommunityOwner).toHaveBeenCalledWith("rawkode.chat");
  });

  test("advertised tenants that fail the owner probe are dropped", async () => {
    const client = probe(["", "a.example"], ["a.example", "b.example", "a.example"]);
    const targets = await resolveAdminTargets(client);
    expect(targets).toEqual({ home: true, tenants: ["a.example"] });
    expect(defaultAdminTenant(targets)).toBeNull();
  });

  test("a failing tenant list or probe degrades to home only", async () => {
    const targets = await resolveAdminTargets({
      isCommunityOwner: async (domain) => {
        if (domain) throw new Error("boom");
        return true;
      },
      administeredTenants: async () => ["x.example"],
    });
    expect(targets).toEqual({ home: true, tenants: [] });
    const none = await resolveAdminTargets({
      isCommunityOwner: async () => false,
      administeredTenants: async () => {
        throw new Error("boom");
      },
    });
    expect(none).toEqual({ home: false, tenants: [] });
  });
});

describe("scopeAdminToTenant", () => {
  const make = () => ({
    adminChannelsCreate: mock(async (_opts: Record<string, unknown>) => ({})),
    adminChannelsUpdate: mock(async (_opts: Record<string, unknown>) => ({})),
    other: mock(() => "x"),
  });

  test("adds the tenant to every admin call and keeps the rest of the options", async () => {
    const client = make();
    const scoped = scopeAdminToTenant(client, "rawkode.chat");
    await scoped.adminChannelsCreate({ name: "general", topic: "hi", isPublic: false, membersOnly: true });
    await scoped.adminChannelsUpdate({ channelJid: "general@rooms.rawkode.chat", name: "x" });
    expect(client.adminChannelsCreate).toHaveBeenCalledWith({
      name: "general",
      topic: "hi",
      isPublic: false,
      membersOnly: true,
      tenantDomain: "rawkode.chat",
    });
    expect(client.adminChannelsUpdate.mock.calls[0]?.[0]).toMatchObject({ tenantDomain: "rawkode.chat" });
    expect(scoped.other()).toBe("x");
  });

  test("home scope leaves the client untouched", () => {
    const client = make();
    expect(scopeAdminToTenant(client, null)).toBe(client);
  });
});

describe("MucAdmin tenant plumbing", () => {
  function setup(wasm: MucAdminWasmClient) {
    return new MucAdmin({
      requireConnectedXmpp: async () => wasm,
      roomJidForChannel: (id) => id,
      emitError: () => {},
      roomAccountDomain: () => null,
    });
  }

  test("channel create/update send the standard settings with tenant_domain", async () => {
    const create = mock(async (_args: unknown) => ({}) as never);
    const update = mock(async (_args: unknown) => ({}) as never);
    const admin = setup({ admin_channels_create: create, admin_channels_update: update });
    await admin.adminChannelsCreate({
      tenantDomain: "rawkode.chat",
      name: "general",
      topic: "Chat",
      isPublic: false,
      membersOnly: true,
    });
    await admin.adminChannelsUpdate({
      tenantDomain: "rawkode.chat",
      channelJid: "general@rooms.rawkode.chat",
      name: "general2",
      topic: "New",
      isPublic: true,
      membersOnly: false,
    });
    expect(create.mock.calls[0]?.[0]).toMatchObject({
      tenant_domain: "rawkode.chat",
      name: "general",
      topic: "Chat",
      is_public: false,
      members_only: true,
    });
    expect(update.mock.calls[0]?.[0]).toMatchObject({
      tenant_domain: "rawkode.chat",
      channel_jid: "general@rooms.rawkode.chat",
      name: "general2",
      topic: "New",
      is_public: true,
      members_only: false,
    });
  });

  test("calls without a tenant address the home server", async () => {
    const list = mock(async (_args: unknown) => ({ entries: [] }) as never);
    const users = mock(async (..._args: unknown[]) => ({ entries: [] }) as never);
    const admin = setup({ admin_spaces_list: list, admin_users_list: users });
    await admin.adminSpacesList({});
    await admin.adminUsersList({ tenantDomain: "rawkode.chat", prefix: "d" });
    expect(list.mock.calls[0]?.[0]).toMatchObject({ tenant_domain: null });
    expect(users.mock.calls[0]).toEqual(["d", null, null, "rawkode.chat"]);
  });

  test("owner probe and tenant list pass through; failures read as not-owner / none", async () => {
    const owner = mock(async (_d?: string | null) => true);
    const admin = setup({ is_community_owner: owner, administered_tenants: async () => ["rawkode.chat"] });
    expect(await admin.isCommunityOwner("rawkode.chat")).toBe(true);
    expect(owner).toHaveBeenCalledWith("rawkode.chat");
    expect(await admin.administeredTenants()).toEqual(["rawkode.chat"]);
    const broken = setup({
      is_community_owner: async () => {
        throw new Error("x");
      },
      administered_tenants: async () => {
        throw new Error("x");
      },
    });
    expect(await broken.isCommunityOwner()).toBe(false);
    expect(await broken.administeredTenants()).toEqual([]);
  });
});

describe("admin dialogs", () => {
  test("create dialog and detail drawer expose description, listed and members-only", () => {
    for (const file of ["ChannelCreateDialog.vue", "ChannelDetailDrawer.vue"]) {
      const source = readFileSync(new URL(`../src/components/admin/${file}`, import.meta.url), "utf8");
      expect(source).toContain("Description");
      expect(source).toContain("Listed in discovery");
      expect(source).toContain("Require explicit membership");
      expect(source).not.toMatch(/federated/i);
    }
  });

  test("the admin view gates on the home and tenant owner probes and scopes the panels", () => {
    const source = readFileSync(new URL("../src/components/admin/AdminView.vue", import.meta.url), "utf8");
    expect(source).toContain("resolveAdminTargets");
    expect(source).toContain("scopeAdminToTenant");
    expect(source).toContain("tenantDomain: tenant.value");
  });
});

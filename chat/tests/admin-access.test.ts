import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import { nextTick, ref } from "vue";
import { useAdminAccess } from "@/shell/controllers/use-admin-access";

function client(owned: string[], advertised: string[] = []) {
  return {
    isCommunityOwner: mock(async (domain?: string | null) => owned.includes(domain ?? "")),
    administeredTenants: mock(async () => advertised),
  };
}
const settle = async () => {
  for (let i = 0; i < 10; i++) await nextTick();
};

describe("useAdminAccess", () => {
  test("stays hidden and does not probe until the connection is online", async () => {
    const c = client([""]);
    const online = ref(false);
    const { canAdmin } = useAdminAccess({ client: ref(c), online });
    await settle();
    expect(canAdmin.value).toBe(false);
    expect(c.isCommunityOwner).not.toHaveBeenCalled();
    online.value = true;
    await settle();
    expect(canAdmin.value).toBe(true);
  });

  test("a home owner sees it; a plain member does not", async () => {
    const owner = useAdminAccess({ client: ref(client([""])), online: ref(true) });
    const member = useAdminAccess({ client: ref(client([])), online: ref(true) });
    await settle();
    expect(owner.canAdmin.value).toBe(true);
    expect(member.canAdmin.value).toBe(false);
  });

  test("an administrator of only a co-hosted tenant sees it", async () => {
    const { canAdmin } = useAdminAccess({
      client: ref(client(["rawkode.chat"], ["rawkode.chat"])),
      online: ref(true),
    });
    await settle();
    expect(canAdmin.value).toBe(true);
  });

  test("probes once per connection and caches the answer", async () => {
    const c = client([""]);
    const { canAdmin } = useAdminAccess({ client: ref(c), online: ref(true) });
    await settle();
    await settle();
    expect(canAdmin.value).toBe(true);
    expect(c.isCommunityOwner).toHaveBeenCalledTimes(1);
  });

  test("a failed probe is retried after reconnect, not before", async () => {
    let fail = true;
    const c = {
      isCommunityOwner: mock(async () => {
        if (fail) throw new Error("offline");
        return true;
      }),
      administeredTenants: mock(async () => [] as string[]),
    };
    const online = ref(true);
    const { canAdmin } = useAdminAccess({ client: ref(c), online });
    await settle();
    expect(canAdmin.value).toBe(false);
    fail = false;
    online.value = false;
    await settle();
    online.value = true;
    await settle();
    expect(canAdmin.value).toBe(true);
  });

  test("a different client resets the cached answer", async () => {
    const holder = ref<ReturnType<typeof client> | null>(client([""]));
    const { canAdmin } = useAdminAccess({ client: holder, online: ref(true) });
    await settle();
    expect(canAdmin.value).toBe(true);
    holder.value = client([]);
    await settle();
    expect(canAdmin.value).toBe(false);
  });
});

describe("AppSidebar admin entry", () => {
  test("is gated on canAdmin and routes through openAdmin", () => {
    const source = readFileSync(new URL("../src/components/community/AppSidebar.vue", import.meta.url), "utf8");
    expect(source).toContain("canAdmin.value ? [...baseViews, adminView] : baseViews");
    expect(source).toContain("go: () => openAdmin()");
  });
});

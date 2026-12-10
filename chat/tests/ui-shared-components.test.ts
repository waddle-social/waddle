import { describe, expect, test } from "bun:test";

import { renderVueComponent, renderVueComponentWithTeleports } from "./helpers/render-vue-sfc";
import { presenceLabel } from "../src/presence/presence-label";

const render = (name: string, props: Record<string, unknown>) =>
  renderVueComponent(`../src/components/ui/${name}.vue`, props, import.meta.url);

describe("PageStatus", () => {
  test("loading is a busy status with the loader", async () => {
    const html = await render("PageStatus", { state: "loading", label: "Loading threads…" });
    expect(html).toContain('role="status"');
    expect(html).toContain('aria-busy="true"');
    expect(html).toContain("wd-waddle");
    expect(html).toContain("Loading threads…");
  });

  test("error is an alert with Try again", async () => {
    const html = await render("PageStatus", { state: "error", message: "Couldn't load threads." });
    expect(html).toContain('role="alert"');
    expect(html).toContain("Couldn&#39;t load threads.");
    expect(html).toContain("Try again");
    expect(html).not.toContain("Retry");
  });

  test("empty shows the title and body at the asked heading level", async () => {
    const html = await render("PageStatus", { state: "empty", title: "All caught up", body: "Nothing unread.", titleTag: "h3" });
    expect(html).toContain('role="status"');
    expect(html).toMatch(/<h3[^>]*>All caught up<\/h3>/);
    expect(html).toContain("Nothing unread.");
    expect(html).not.toContain("Try again");
  });
});

describe("MobilePageHeader", () => {
  test("renders a Back button and the title", async () => {
    const html = await render("MobilePageHeader", { title: "Inbox" });
    expect(html).toContain('aria-label="Back"');
    expect(html).toContain("Inbox");
  });
});

describe("IconButton", () => {
  test("the label is the accessible name", async () => {
    const html = await render("IconButton", { label: "Refresh", disabled: true });
    expect(html).toContain('aria-label="Refresh"');
    expect(html).toContain("wd-iconbtn");
    expect(html).toContain("disabled");
  });
});

describe("ConfirmDialog", () => {
  test("keeps its confirm label while loading and has a plain Close", async () => {
    const { teleports } = await renderVueComponentWithTeleports(
      "../src/components/ui/ConfirmDialog.vue",
      { open: true, title: "Leave room?", message: "You can rejoin later.", confirmLabel: "Leave", loading: true },
      import.meta.url,
    );
    const html = Object.values(teleports).join("");
    expect(html).toContain('aria-label="Close"');
    expect(html).toContain('aria-busy="true"');
    expect(html).toMatch(/Leave\s*<\/button>/);
    expect(html).not.toContain("Deleting");
  });
});

describe("presenceLabel", () => {
  test("names every state in sentence case", () => {
    expect(presenceLabel("online")).toBe("Online");
    expect(presenceLabel("available")).toBe("Online");
    expect(presenceLabel("chat")).toBe("Free to chat");
    expect(presenceLabel("away")).toBe("Away");
    expect(presenceLabel("xa")).toBe("Away");
    expect(presenceLabel("dnd")).toBe("Do not disturb");
    expect(presenceLabel("offline")).toBe("Offline");
  });
});

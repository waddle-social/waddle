import { describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";

const session = { jid: "alice@example.com", username: "alice", avatar_url: null };

function render(props: Record<string, unknown> = {}): Promise<string> {
  return renderVueComponent("../src/components/chat/UserSettingsPage.vue", { session, xmppClient: null, ...props }, import.meta.url);
}

describe("UserSettingsPage", () => {
  test("has a way back, notifications, voice & video and sign out; Listening is a status tab", async () => {
    const html = await render({ notificationPermission: "granted", notificationsEnabled: true });

    expect(html).toContain("Back");
    expect(html).toContain("Mood &amp; activity");
    expect(html).toContain('<button type="button" aria-pressed="false">Listening</button>');
    expect(html).not.toContain("snake_case");
    expect(html).toContain("Desktop notifications are on for this device.");
    expect(html).toContain("Message sounds");
    expect(html).toContain("Voice &amp; video");
    expect(html).toContain("Sign out");
    // Appearance holds the colour switch; Messages no longer does.
    expect(html.indexOf("Colorize names and avatars")).toBeLessThan(html.indexOf('id="notifications"'));
  });

  test("a browser block disables the desktop notification switch and says why", async () => {
    const html = await render({ notificationPermission: "denied" });

    expect(html).toContain("Blocked by the browser.");
    expect(html).toMatch(/role="switch"[^>]*disabled[^>]*aria-labelledby="desktop-notifications-title"/);
  });
});

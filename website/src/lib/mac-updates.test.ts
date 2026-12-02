import { afterEach, describe, expect, it } from "bun:test";

import { macAppcastResponse, macDownloadResponse } from "./mac-updates";

const originalFetch = globalThis.fetch;
const branch = "https://raw.githubusercontent.com/waddle-social/waddle/appcast";

function serve(files: Record<string, Response>) {
	globalThis.fetch = (async (input) => files[String(input)] ?? new Response("", { status: 404 })) as typeof fetch;
}

afterEach(() => {
	globalThis.fetch = originalFetch;
});

describe("mac update feed", () => {
	it("serves the appcast branch's feed as XML", async () => {
		serve({ [`${branch}/macos.xml`]: new Response("<rss/>") });
		const response = await macAppcastResponse();
		expect(response.status).toBe(200);
		expect(response.headers.get("content-type")).toContain("application/xml");
		expect(await response.text()).toBe("<rss/>");
	});

	it("is a gateway error while the feed cannot be fetched", async () => {
		serve({});
		expect((await macAppcastResponse()).status).toBe(502);
	});
});

describe("mac download link", () => {
	it("redirects to the release's disk image", async () => {
		const url = "https://github.com/waddle-social/waddle/releases/download/macos-v0.1.0/waddle-macos.dmg";
		serve({ [`${branch}/macos.json`]: Response.json({ release: { url }, unstable: null }) });
		const response = await macDownloadResponse();
		expect(response.status).toBe(302);
		expect(response.headers.get("location")).toBe(url);
	});

	it("is not found before the first release", async () => {
		serve({ [`${branch}/macos.json`]: Response.json({ release: null, unstable: { url: "https://example.test/x.dmg" } }) });
		expect((await macDownloadResponse()).status).toBe(404);
	});
});

// The Mac app's update feed and download link. Every shipped Developer ID
// build asks https://waddle.social/appcast/macos.xml, so that address is
// permanent; where the feed is kept behind it is not. Today that is the
// repository's `appcast` branch, written by apps/apple/scripts/update-feed.ts.

const FEED_SOURCE = "https://raw.githubusercontent.com/waddle-social/waddle/appcast";

// GitHub serves a branch file a few minutes stale already.
const CACHE = { "cache-control": "public, max-age=300" };

/** The appcast Sparkle reads. Sparkle verifies each update's signature, not this response. */
export async function macAppcastResponse(): Promise<Response> {
	const upstream = await fetch(`${FEED_SOURCE}/macos.xml`);
	if (!upstream.ok) return new Response("update feed unavailable", { status: 502 });
	return new Response(upstream.body, {
		headers: { ...CACHE, "content-type": "application/xml; charset=utf-8" },
	});
}

/** Redirects to the current release's disk image. */
export async function macDownloadResponse(): Promise<Response> {
	const upstream = await fetch(`${FEED_SOURCE}/macos.json`);
	if (!upstream.ok) return new Response("download unavailable", { status: 502 });
	const feed = (await upstream.json()) as { release?: { url?: unknown } | null };
	const url = feed.release?.url;
	if (typeof url !== "string") return new Response("no release yet", { status: 404 });
	return new Response(null, { status: 302, headers: { ...CACHE, location: url } });
}

import type { APIRoute } from "astro";

/**
 * Lets the Waddle app for Mac, iPad and iPhone open meeting links itself
 * (Apple's universal links). The app names this domain in its Associated
 * Domains entitlement (`apps/apple/project.yml`); the system then asks here
 * whether the domain agrees, and for which paths. It follows no redirect.
 */
export const GET = (() =>
  Response.json(
    {
      applinks: {
        details: [
          {
            appIDs: ["F469T889XJ.social.waddle.app"],
            // The link, and the address bar's form of it (`/a/<account key>`,
            // 16 characters). A `*` for the key would take other pages too,
            // such as an extension's in a room called "meet". The app shows
            // something for whatever matches (`MeetingLink`).
            components: [{ "/": "/meet/*" }, { "/": `/a/${"?".repeat(16)}/meet/*` }],
          },
        ],
      },
    },
    { headers: { "content-type": "application/json" } },
  )) satisfies APIRoute;

# Chat

Minimal Astro + Svelte client for `waddle-server`, wired for Cloudflare Workers, Tailwind 4, Bun, and `cuenv`.

## Commands

Run these from [`chat/`](/Users/icepuma/development/waddle/chat):

```sh
cuenv task install
cuenv task dev
cuenv task build
cuenv task deployPreview
cuenv task deployProduction
```

If you need Cloudflare runtime types without a full build:

```sh
cuenv task generateTypes
```

## Local Setup

1. Copy `.dev.vars.example` to `.dev.vars`.
2. Set `SERVER_BASE_URL` in `.dev.vars` to `http://localhost:3000`.
3. Generate Cloudflare runtime types if needed:
   - `bun run generate-types`

## Notes

- `astro.config.mjs` is the source of truth for Astro configuration.
- `chat` does not authenticate against Colony directly. It sends the browser to `waddle-server`, which owns the Waddle session and delegates to Colony.
- `wrangler.jsonc` is aligned with the Cloudflare adapter setup used in `colony/`.
- `cuenv task dev` runs the Wrangler local runtime for the built worker.
- The `cuenv` tasks use Bun only. Do not introduce `npm`, `pnpm`, or `yarn`.

### Ambiguous legacy room IDs

The web client still uses local room IDs in selection and routes. If explicit
room discovery, selection or an explicit member-query override observes the
same ID at distinct bare room addresses, that ID is quarantined for the lifetime of the XMPP client object.
Refreshes, incomplete catalogs, reconnects and explicit selection cannot clear
it. Correct the catalog/bookmarks and reload to create a fresh client. Other
unique rooms remain usable; duplicate observations of the same address are
harmless under the existing bare-JID comparison convention.

Quarantined IDs cannot select a room, fall back to the inferred local service,
start ID-addressed history/admin operations, or enqueue new messages. An
inferred address before discovery is not itself authoritative evidence, so a
unique custom MUC service can still be discovered normally. Known addresses
remain bound across catalog omission; omission does not restore the local guess.
Previously started
operations and queued messages with an already captured room JID retain that
exact destination. This does not migrate routes or stored state, qualify space
identities, define new JID canonicalization, or enable federation.

### Checking release recovery

Run `bun run build:lib` and `bun run smoke:lib` with Chromium installed
(set `CHROMIUM_PATH` to its executable if needed). The smoke test makes
the first WASM module request return 404 during server lookup, clicks
Refresh and checks that the next lookup fetches the module successfully.

In a signed-in tab, leave an update waiting while joining a call. Refresh
should appear only after leaving. Dismiss the notice and check that
Settings → About still offers Refresh. The worker keeps previously fetched
hashed assets for one extra release. An asset never fetched by that tab
may require a refresh if the deployment no longer serves it.

When Faro is configured, sum the `count` values of
`chat.client.chunk.failed` by release and `chunk` (`wasm`, `calls`, `emoji`).
Investigate three or more failures for one release in five minutes by
checking its asset availability and cache headers. The counter includes
network failures and does not establish that a deployment removed a file.

## Attachment previews

For supported images and videos, the browser creates a static preview with a
maximum edge of 480 pixels and a maximum size of 256 KiB. If the browser cannot
create or upload a preview, it sends only the encrypted original.

The message contains one [XEP-0447](https://xmpp.org/extensions/xep-0447.html)
file share per original. The original has an XEP-0448 encrypted source.
Its XEP-0446 metadata can contain an [XEP-0264](https://xmpp.org/extensions/xep-0264.html)
thumbnail. Clients that ignore this metadata see only the original.

The browser encrypts the preview separately with a fresh AES-256-GCM key and
IV. The thumbnail URI uses the [AESGCM URI format](https://xmpp.org/extensions/xep-0454.html#aesgcm).
The receiver removes the fragment and restores HTTPS before it downloads the
ciphertext. It verifies the GCM tag before display. Never link to the URI or
log it. The fragment contains the IV and key.

This use of the URI in thumbnail metadata does not require the receiver to
support an additional file share. Support for this combination varies by
client. Waddle uses only the URI format from XEP-0454. It does not send an
OMEMO body. The XMPP server can read keys in unencrypted stanzas.

# Onboarding a tenant domain without DNS access

A tenant brings its own XMPP domain (`rawkode.chat`, `rawkode.academy`, ...).
Waddle never holds credentials for the tenant's DNS zone, which may sit in
another Cloudflare account or at another provider. The tenant publishes a small
set of records once; everything else is issued and renewed by Waddle.

## Why the certificate must name the tenant's domain

A peer server dials the XMPP domain it wants, finds our host through SRV, and
verifies the certificate against the **XMPP domain**, not against the SRV
target. An SRV answer without DNSSEC is not a reference identity (RFC 6120
section 13.7.2.1). The certificate presented for `rawkode.chat` must therefore
name `rawkode.chat`, and the same holds for each component domain that takes
part in S2S: `muc.rawkode.chat` and `spaces.rawkode.chat`.

## How it is issued

ACME DNS-01 with CNAME delegation (RFC 8555 section 8.4). For each name on the
certificate the tenant points `_acme-challenge.<name>` at a name inside
`acme.waddle.social`. cert-manager writes the TXT challenge at that target, in a
zone Waddle controls, and Let's Encrypt follows the CNAME when it validates.

- The delegation is per label. It lets Waddle answer a challenge for exactly the
  named labels and nothing else in the tenant's zone.
- The tenant needs no web server on the domain. HTTP-01 and TLS-ALPN-01 would
  need the apex and each component to resolve to Waddle, which a tenant whose
  apex hosts a website cannot give.
- The CNAME also proves the tenant controls the domain: without it no
  certificate is issued.
- Names are explicit, never wildcards: not every XMPP server accepts a wildcard
  as a reference identity.

Not used as the primary mechanism: POSH (RFC 7711) and DANE (RFC 7673) need
support in the peer; common servers do not honour them for S2S, so a
certificate that names the domain is the only portable choice.

## The records a tenant publishes

Replace `<domain>` with the tenant's `tenantId`. TTL 300 to 3600 is fine.

```text
; 1. Certificate issuance: one CNAME per name on the certificate.
_acme-challenge.<domain>.         CNAME <domain>.acme.waddle.social.
_acme-challenge.muc.<domain>.     CNAME muc.<domain>.acme.waddle.social.
_acme-challenge.spaces.<domain>.  CNAME spaces.<domain>.acme.waddle.social.

; 2. Server-to-server discovery (RFC 6120 section 3.2.1).
_xmpp-server._tcp.<domain>.         SRV 0 5 5269 xmpp.waddle.social.
_xmpp-server._tcp.muc.<domain>.     SRV 0 5 5269 xmpp.waddle.social.
_xmpp-server._tcp.spaces.<domain>.  SRV 0 5 5269 xmpp.waddle.social.
```

Optional, for clients that use XEP-0156 DNS discovery of the WebSocket
endpoint:

```text
_xmppconnect.<domain>.  TXT "_xmpp-client-websocket=wss://xmpp.waddle.social/ws"
```

Notes:

- A CNAME may not share its name with another record. `_acme-challenge.<domain>`
  must hold nothing else, so a tenant that already validates certificates for
  that name by other means must move that to its own delegation first.
- If the zone has CAA records they must allow `letsencrypt.org`
  (`CAA 0 issue "letsencrypt.org"`). Adding `;validationmethods=dns-01`
  (RFC 8657) is compatible.
- The tenant's web hostnames (`spec.ingress.hostnames`, for example
  `waddle.rawkode.chat` or `xmpp.rawkode.academy`) use HTTP-01 and need an `A`
  record for `51.159.109.202` or a CNAME to `xmpp.waddle.social`. They are
  separate from the records above and are not S2S names.

## Onboarding order

1. The tenant publishes the three `_acme-challenge` CNAMEs. Check them:

   ```sh
   dig +short CNAME _acme-challenge.rawkode.chat
   ```

2. Apply the `WaddleTenant`
   (`infrastructure/waddle.cloud/gitops/waddle-next/waddletenant-*.yaml`) and
   add the tenant's domains and credentials to `s2s-configmap.yaml`. The
   operator creates `Certificate/waddle-tenant-<name>-s2s-tls`.
3. Watch the tenant's `S2sCertificateReady` condition. While the certificate is
   pending, its message lists the CNAMEs still needed:

   ```sh
   kubectl -n waddle-next get waddletenant rawkode-chat \
     -o jsonpath='{.status.conditions[?(@.type=="S2sCertificateReady")].message}'
   ```

4. The tenant publishes the SRV records (they may also be published first).
   The server pod rolls when the set of tenants changes, and loads the new
   certificate at startup.

`s2s.toml` is read when the server starts and every listed domain needs its
certificate then. Publish the CNAMEs before adding a tenant to `s2s.toml`, or
the server does not start S2S.

## Renewal

cert-manager renews 30 days before expiry through the same CNAMEs; they must
stay in place. The server reads certificates only at startup (S2S has no
reload), so a renewed certificate is presented after the next pod restart. Keep
restarts inside the 60 days between renewals until the server reloads
credentials.

## The records for the production tenants

`rawkode.chat` and `rawkode.academy` are in the rawkode-academy monorepo
(`infrastructure/dns/domains/`), in cuenv syntax:

```cue
// rawkode.chat.cue
cname: {
	"_acme-challenge":        target: "rawkode.chat.acme.waddle.social"
	"_acme-challenge.muc":    target: "muc.rawkode.chat.acme.waddle.social"
	"_acme-challenge.spaces": target: "spaces.rawkode.chat.acme.waddle.social"
}

// rawkode.academy.cue
cname: {
	"_acme-challenge":        target: "rawkode.academy.acme.waddle.social"
}
```

`rawkode.academy` is identity only (`rooms: []`), so the operator requests a
certificate for the apex alone and it publishes no `muc.` or `spaces.`
delegation records.

The SRV records for both zones are already there (rawkode-academy#1837). The
`waddle.social` and `example.waddle.social` tenants sit in a zone Waddle
controls: cert-manager solves them directly and external-dns publishes their
SRV records.

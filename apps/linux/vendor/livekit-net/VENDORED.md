Vendored from livekit-net 0.2.1 (https://github.com/livekit/rust-sdks).
Changed, so that LiveKit signalling negotiates post-quantum key exchange with
the process-wide aws-lc-rs provider the app installs:

- `Cargo.toml`: reqwest uses its `*-no-provider` rustls features, and
  tokio-rustls uses `aws-lc-rs` instead of `ring`.
- `src/native/tls.rs` and two tests: `aws_lc_rs` instead of `ring`.

Cargo ignores this copy without failing when `livekit` asks for a newer
livekit-net: `Cargo.lock` then gains a `[[patch.unused]]` entry. Update this
directory in the same change.

Drop this directory and the `[patch.crates-io]` entry once livekit-net offers a
provider-neutral rustls feature.

Vendored from livekit-net 0.2.0 (https://github.com/livekit/rust-sdks). Only
Cargo.toml changed: reqwest uses its `*-no-provider` rustls features and
tokio-rustls uses `aws-lc-rs` instead of `ring`, so LiveKit signalling
negotiates post-quantum key exchange with the process-wide aws-lc-rs provider
the app installs. Drop this directory and the `[patch.crates-io]` entry once
livekit-net offers a provider-neutral rustls feature.

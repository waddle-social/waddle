Vendored from prescience 0.1.0 (https://github.com/rawkode/prescience), trimmed
to the library sources. Changes: tonic 0.12 to 0.14 and prost 0.13 to 0.14
(tonic-prost, tonic-prost-build), with the `tls-rustls` feature on tonic's
aws-lc-rs provider, so the SpiceDB TLS channel negotiates post-quantum key
exchange and `ring` leaves the dependency graph. Drop this directory and the
`[patch.crates-io]` entry once upstream prescience ships the same move.

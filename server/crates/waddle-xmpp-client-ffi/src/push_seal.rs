//! Post-quantum FCM envelope keys for Android (`waddle_xmpp_core::push_seal`).
//!
//! The Push Service seals each FCM envelope with X-Wing HPKE to the
//! device's public key. Tink on Android has no X-Wing, so the app
//! generates the key pair and opens envelopes through these exports,
//! which share the server's implementation.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use waddle_xmpp_core::push_seal::{self, PushSealPrivateKey};

/// A fresh sealing key pair. `public_key` is the base64url value to
/// register as the `fcm-seal-key`; `private_key` must be stored only
/// under a platform key wrapper.
#[derive(uniffi::Record)]
pub struct WaddlePushSealKeyPair {
    pub public_key: String,
    pub private_key: Vec<u8>,
}

/// Generate a key pair; `None` only if the crypto library fails.
#[uniffi::export]
pub fn push_seal_generate() -> Option<WaddlePushSealKeyPair> {
    match push_seal::generate() {
        Ok((private, public)) => Some(WaddlePushSealKeyPair {
            public_key: URL_SAFE_NO_PAD.encode(public.as_bytes()),
            private_key: private.as_bytes().to_vec(),
        }),
        Err(error) => {
            tracing::warn!(%error, "push seal key generation failed");
            None
        }
    }
}

/// Open the FCM `payload` data value (base64url sealed envelope) with
/// `private_key`. `None` for anything that does not open; the reason is
/// logged, never the bytes.
#[uniffi::export]
pub fn push_seal_open(private_key: Vec<u8>, payload: String) -> Option<Vec<u8>> {
    let private_key = zeroize::Zeroizing::new(private_key);
    let opened = PushSealPrivateKey::from_bytes(&private_key).and_then(|key| {
        let sealed = URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .map_err(|_| push_seal::PushSealError::Open)?;
        push_seal::open(&key, &sealed)
    });
    match opened {
        Ok(plaintext) => Some(plaintext.to_vec()),
        Err(error) => {
            tracing::debug!(%error, "push seal open failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_xmpp_core::push_seal::PushSealPublicKey;

    /// What the server does (`fcm_dispatch`): decode the registered key,
    /// seal, base64url-encode into the FCM data field.
    fn server_seal(registered: &str, plaintext: &[u8]) -> String {
        let key = PushSealPublicKey::from_bytes(&URL_SAFE_NO_PAD.decode(registered).expect("b64"))
            .expect("registered key");
        URL_SAFE_NO_PAD.encode(push_seal::seal(&key, plaintext, 1024).expect("seal"))
    }

    #[test]
    fn server_sealed_envelope_opens_on_the_device() {
        let pair = push_seal_generate().expect("key pair");
        let payload = server_seal(&pair.public_key, b"{\"v\":1}");
        assert_eq!(
            push_seal_open(pair.private_key, payload).as_deref(),
            Some(&b"{\"v\":1}"[..])
        );
    }

    #[test]
    fn anything_that_does_not_open_is_none() {
        let pair = push_seal_generate().expect("key pair");
        let other = push_seal_generate().expect("key pair");
        let payload = server_seal(&pair.public_key, b"x");
        assert_eq!(push_seal_open(other.private_key, payload.clone()), None);
        assert_eq!(push_seal_open(vec![0; 8], payload), None);
        assert_eq!(
            push_seal_open(pair.private_key.clone(), "not*base64".into()),
            None
        );
        assert_eq!(
            push_seal_open(pair.private_key, URL_SAFE_NO_PAD.encode([0; 8])),
            None
        );
    }
}

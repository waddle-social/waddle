//! Post-quantum sealing of native push envelopes (`urn:waddle:push:seal:0`).
//!
//! [RFC 9180] HPKE base mode, single shot, with:
//!
//! - KEM: X-Wing (`draft-connolly-cfrg-xwing-kem-11`, HPKE id `0x647a`),
//!   the hybrid of ML-KEM-768 and X25519. The envelope stays confidential
//!   unless both are broken, so recorded ciphertext survives a quantum
//!   attacker.
//! - KDF: HKDF-SHA256 (`0x0001`). AEAD: AES-256-GCM (`0x0002`).
//!
//! The sealed form is `enc (1120 bytes) || ciphertext`. The plaintext is
//! padded to a fixed bucket as `plaintext || 0x02 || 0x00*` before
//! sealing, so the size reveals only the bucket.
//!
//! Waddle is at both ends (the Push Service seals, the Android app opens
//! through the FFI), so this is used for FCM, where Google only relays
//! the bytes. Browser Web Push stays on RFC 8291, which browsers mandate.
//!
//! ## Private key format
//!
//! aws-lc-rs cannot derive ML-KEM-768 from the draft's 32-byte seed, so
//! the private key is kept expanded: the FIPS 203 decapsulation key
//! (2400 bytes) followed by the X25519 private key (32 bytes). The draft
//! (§5.5.1) allows caching the expanded key; it must never be sent to
//! another implementation, and here it never leaves the device that
//! generated it. Public keys and ciphertexts are the standard X-Wing
//! encodings.
//!
//! [RFC 9180]: https://www.rfc-editor.org/rfc/rfc9180

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use aws_lc_rs::agreement::{self, UnparsedPublicKey, X25519};
use aws_lc_rs::digest::{self, SHA3_256};
use aws_lc_rs::encoding::{AsBigEndian, Curve25519SeedBin};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::hmac;
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use thiserror::Error;
use zeroize::Zeroizing;

/// ML-KEM-768 encapsulation key length.
const ML_KEM_PUBLIC_KEY_LEN: usize = 1184;
/// ML-KEM-768 FIPS 203 decapsulation key length.
const ML_KEM_PRIVATE_KEY_LEN: usize = 2400;
/// ML-KEM-768 ciphertext length.
const ML_KEM_CIPHERTEXT_LEN: usize = 1088;
/// X25519 key, ciphertext (ephemeral public key) and shared-secret length.
const X25519_LEN: usize = 32;

/// X-Wing encapsulation key length (`Npk`).
pub const PUBLIC_KEY_LEN: usize = ML_KEM_PUBLIC_KEY_LEN + X25519_LEN;
/// Expanded private key length (see the module docs).
pub const PRIVATE_KEY_LEN: usize = ML_KEM_PRIVATE_KEY_LEN + X25519_LEN;
/// X-Wing ciphertext length (`Nenc`).
pub const ENC_LEN: usize = ML_KEM_CIPHERTEXT_LEN + X25519_LEN;
/// AES-256-GCM tag length.
const TAG_LEN: usize = 16;
/// Bytes [`seal`] adds to the bucket: enc, padding delimiter and tag.
pub const OVERHEAD: usize = ENC_LEN + 1 + TAG_LEN;

/// `XWingLabel` (`\./` `/^\`).
const XWING_LABEL: &[u8] = b"\\.//^\\";
/// `"HPKE" || kem_id || kdf_id || aead_id`.
const SUITE_ID: &[u8] = b"HPKE\x64\x7a\x00\x01\x00\x02";
/// RFC 9180 labeled-KDF version prefix.
const HPKE_VERSION: &[u8] = b"HPKE-v1";
/// HPKE `info`: binds every sealed envelope to this use.
const INFO: &[u8] = b"urn:waddle:push:seal:0";
/// Padding delimiter after the plaintext.
const PAD_DELIMITER: u8 = 0x02;
/// AES-256-GCM key length (`Nk`).
const KEY_LEN: usize = 32;
/// AES-GCM nonce length (`Nn`).
const NONCE_LEN: usize = 12;

/// Why sealing or opening failed. Carries no key or plaintext bytes.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PushSealError {
    /// The public key is not a valid X-Wing encapsulation key.
    #[error("invalid X-Wing public key")]
    InvalidPublicKey,
    /// The private key is not a valid expanded X-Wing private key.
    #[error("invalid X-Wing private key")]
    InvalidPrivateKey,
    /// The plaintext does not fit the requested bucket.
    #[error("plaintext is {len} bytes, over the {bucket}-byte bucket")]
    PayloadTooLarge {
        /// Plaintext length.
        len: usize,
        /// Bucket size.
        bucket: usize,
    },
    /// The sealed bytes did not open: wrong key, tampered or malformed.
    #[error("sealed payload did not open")]
    Open,
    /// The crypto library reported an internal failure.
    #[error("crypto operation failed")]
    Crypto,
}

impl From<Unspecified> for PushSealError {
    fn from(_: Unspecified) -> Self {
        Self::Crypto
    }
}

/// A validated X-Wing encapsulation key.
#[derive(Clone, PartialEq, Eq)]
pub struct PushSealPublicKey(Box<[u8]>);

impl PushSealPublicKey {
    /// Validate a 1216-byte X-Wing encapsulation key.
    ///
    /// # Errors
    /// [`PushSealError::InvalidPublicKey`] for a wrong length, an
    /// ML-KEM key that fails the FIPS 203 check, or an X25519 key that
    /// no agreement accepts (a low-order point), so a key that could
    /// never be sealed to is refused up front.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PushSealError> {
        if bytes.len() != PUBLIC_KEY_LEN {
            return Err(PushSealError::InvalidPublicKey);
        }
        let (pk_m, pk_x) = bytes.split_at(ML_KEM_PUBLIC_KEY_LEN);
        EncapsulationKey::new(&ML_KEM_768, pk_m).map_err(|_| PushSealError::InvalidPublicKey)?;
        let probe = agreement::PrivateKey::generate(&X25519)?;
        x25519_agree(&probe, pk_x).map_err(|_| PushSealError::InvalidPublicKey)?;
        Ok(Self(bytes.into()))
    }

    /// The encoded key.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for PushSealPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PushSealPublicKey(<{} bytes>)", self.0.len())
    }
}

/// An expanded X-Wing private key, zeroized on drop.
pub struct PushSealPrivateKey(Zeroizing<Vec<u8>>);

impl PushSealPrivateKey {
    /// Wrap stored private key bytes. Only the length is checked here;
    /// corrupt bytes make [`open`] fail.
    ///
    /// # Errors
    /// [`PushSealError::InvalidPrivateKey`] for a wrong length.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PushSealError> {
        if bytes.len() != PRIVATE_KEY_LEN {
            return Err(PushSealError::InvalidPrivateKey);
        }
        Ok(Self(Zeroizing::new(bytes.to_vec())))
    }

    /// The encoded key, for storage under a platform key wrapper.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for PushSealPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PushSealPrivateKey(<redacted>)")
    }
}

/// Generate a fresh key pair.
///
/// # Errors
/// [`PushSealError::Crypto`] if key generation fails.
pub fn generate() -> Result<(PushSealPrivateKey, PushSealPublicKey), PushSealError> {
    let ml_kem = DecapsulationKey::generate(&ML_KEM_768)?;
    let x25519 = agreement::PrivateKey::generate(&X25519)?;
    let x25519_secret: Curve25519SeedBin<'_> = x25519.as_be_bytes()?;

    let mut private = Zeroizing::new(Vec::with_capacity(PRIVATE_KEY_LEN));
    private.extend_from_slice(ml_kem.key_bytes()?.as_ref());
    private.extend_from_slice(x25519_secret.as_ref());

    let mut public = Vec::with_capacity(PUBLIC_KEY_LEN);
    public.extend_from_slice(ml_kem.encapsulation_key()?.key_bytes()?.as_ref());
    public.extend_from_slice(x25519.compute_public_key()?.as_ref());

    if private.len() != PRIVATE_KEY_LEN || public.len() != PUBLIC_KEY_LEN {
        return Err(PushSealError::Crypto);
    }
    Ok((
        PushSealPrivateKey(private),
        PushSealPublicKey(public.into_boxed_slice()),
    ))
}

/// Seal `plaintext` to `recipient`, padded to `bucket` bytes. The result
/// is `bucket + OVERHEAD` bytes long whatever the plaintext length.
///
/// # Errors
/// [`PushSealError::PayloadTooLarge`] when `plaintext` exceeds `bucket`;
/// [`PushSealError::Crypto`] on an internal failure.
pub fn seal(
    recipient: &PushSealPublicKey,
    plaintext: &[u8],
    bucket: usize,
) -> Result<Vec<u8>, PushSealError> {
    if plaintext.len() > bucket {
        return Err(PushSealError::PayloadTooLarge {
            len: plaintext.len(),
            bucket,
        });
    }
    let (pk_m, pk_x) = recipient.0.split_at(ML_KEM_PUBLIC_KEY_LEN);

    let (ct_m, ss_m) = EncapsulationKey::new(&ML_KEM_768, pk_m)
        .map_err(|_| PushSealError::InvalidPublicKey)?
        .encapsulate()?;
    let ephemeral = agreement::PrivateKey::generate(&X25519)?;
    let ct_x = ephemeral.compute_public_key()?;
    let ss_x = x25519_agree(&ephemeral, pk_x).map_err(|_| PushSealError::InvalidPublicKey)?;
    let shared = combiner(ss_m.as_ref(), &ss_x[..], ct_x.as_ref(), pk_x);
    let (key, nonce) = key_schedule(&shared);

    let mut out = Vec::with_capacity(bucket + OVERHEAD);
    out.extend_from_slice(ct_m.as_ref());
    out.extend_from_slice(ct_x.as_ref());
    let mut body = Zeroizing::new(Vec::with_capacity(bucket + 1 + TAG_LEN));
    body.extend_from_slice(plaintext);
    body.push(PAD_DELIMITER);
    body.resize(bucket + 1, 0);
    aead_key(&key[..])?.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut *body,
    )?;
    out.extend_from_slice(&body);
    Ok(out)
}

/// Open a [`seal`]ed payload with `recipient`'s private key and strip
/// the padding.
///
/// # Errors
/// [`PushSealError::InvalidPrivateKey`] for an unusable key, and
/// [`PushSealError::Open`] for anything that does not decrypt.
pub fn open(
    recipient: &PushSealPrivateKey,
    sealed: &[u8],
) -> Result<Zeroizing<Vec<u8>>, PushSealError> {
    if sealed.len() < OVERHEAD {
        return Err(PushSealError::Open);
    }
    let (sk_m, sk_x) = recipient.0.split_at(ML_KEM_PRIVATE_KEY_LEN);
    let ml_kem =
        DecapsulationKey::new(&ML_KEM_768, sk_m).map_err(|_| PushSealError::InvalidPrivateKey)?;
    let x25519 = agreement::PrivateKey::from_private_key(&X25519, sk_x)
        .map_err(|_| PushSealError::InvalidPrivateKey)?;
    let pk_x = x25519.compute_public_key()?;

    let (enc, ciphertext) = sealed.split_at(ENC_LEN);
    let (ct_m, ct_x) = enc.split_at(ML_KEM_CIPHERTEXT_LEN);
    let ss_m = ml_kem
        .decapsulate(Ciphertext::from(ct_m))
        .map_err(|_| PushSealError::Open)?;
    let ss_x = x25519_agree(&x25519, ct_x).map_err(|_| PushSealError::Open)?;
    let shared = combiner(ss_m.as_ref(), &ss_x[..], ct_x, pk_x.as_ref());
    let (key, nonce) = key_schedule(&shared);

    let mut body = Zeroizing::new(ciphertext.to_vec());
    let opened_len = aead_key(&key[..])?
        .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut body)
        .map_err(|_| PushSealError::Open)?
        .len();
    body.truncate(opened_len);
    let delimiter = body
        .iter()
        .rposition(|&byte| byte != 0)
        .filter(|&at| body[at] == PAD_DELIMITER)
        .ok_or(PushSealError::Open)?;
    body.truncate(delimiter);
    Ok(body)
}

fn x25519_agree(
    private: &agreement::PrivateKey,
    peer: &[u8],
) -> Result<Zeroizing<[u8; X25519_LEN]>, Unspecified> {
    agreement::agree(
        private,
        UnparsedPublicKey::new(&X25519, peer),
        Unspecified,
        |secret| {
            let mut out = Zeroizing::new([0u8; X25519_LEN]);
            if secret.len() != X25519_LEN {
                return Err(Unspecified);
            }
            out.copy_from_slice(secret);
            Ok(out)
        },
    )
}

/// X-Wing §5.3.
fn combiner(ss_m: &[u8], ss_x: &[u8], ct_x: &[u8], pk_x: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut hash = digest::Context::new(&SHA3_256);
    for part in [ss_m, ss_x, ct_x, pk_x, XWING_LABEL] {
        hash.update(part);
    }
    Zeroizing::new(hash.finish().as_ref().to_vec())
}

/// RFC 9180 §5.1 `KeySchedule` for mode_base with an empty PSK: the
/// AEAD key and base nonce (the only nonce, for a single-shot seal).
fn key_schedule(shared_secret: &[u8]) -> (Zeroizing<[u8; KEY_LEN]>, [u8; NONCE_LEN]) {
    let psk_id_hash = labeled_extract(&[], b"psk_id_hash", &[]);
    let info_hash = labeled_extract(&[], b"info_hash", INFO);
    let mut context = Vec::with_capacity(1 + 2 * psk_id_hash.as_ref().len());
    context.push(0x00); // mode_base
    context.extend_from_slice(psk_id_hash.as_ref());
    context.extend_from_slice(info_hash.as_ref());

    let secret = labeled_extract(shared_secret, b"secret", &[]);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    key.copy_from_slice(&labeled_expand(secret.as_ref(), b"key", &context, KEY_LEN));
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&labeled_expand(
        secret.as_ref(),
        b"base_nonce",
        &context,
        NONCE_LEN,
    ));
    (key, nonce)
}

/// `LabeledExtract`: HKDF-Extract (HMAC-SHA256 keyed by the salt) over
/// `"HPKE-v1" || suite_id || label || ikm`.
fn labeled_extract(salt: &[u8], label: &[u8], ikm: &[u8]) -> hmac::Tag {
    let mut mac = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, salt));
    for part in [HPKE_VERSION, SUITE_ID, label, ikm] {
        mac.update(part);
    }
    mac.sign()
}

/// `LabeledExpand` for `len` ≤ 32: one HKDF-Expand block,
/// `HMAC(prk, I2OSP(len, 2) || "HPKE-v1" || suite_id || label || info || 0x01)`.
fn labeled_expand(prk: &[u8], label: &[u8], info: &[u8], len: usize) -> Zeroizing<Vec<u8>> {
    debug_assert!(len <= 32 && len <= usize::from(u16::MAX));
    let len_prefix = u16::try_from(len).unwrap_or(u16::MAX).to_be_bytes();
    let mut mac = hmac::Context::with_key(&hmac::Key::new(hmac::HMAC_SHA256, prk));
    for part in [
        &len_prefix[..],
        HPKE_VERSION,
        SUITE_ID,
        label,
        info,
        &[0x01],
    ] {
        mac.update(part);
    }
    let mut block = Zeroizing::new(mac.sign().as_ref().to_vec());
    block.truncate(len);
    block
}

fn aead_key(key: &[u8]) -> Result<LessSafeKey, Unspecified> {
    Ok(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (PushSealPrivateKey, PushSealPublicKey) {
        generate().expect("key pair")
    }

    #[test]
    fn round_trip_strips_padding_and_has_bucket_sized_output() {
        let (private, public) = pair();
        for plaintext in [&b""[..], b"x", b"{\"v\":1,\"class\":\"dm\"}"] {
            let sealed = seal(&public, plaintext, 256).expect("seal");
            assert_eq!(sealed.len(), 256 + OVERHEAD);
            assert_eq!(open(&private, &sealed).expect("open").as_slice(), plaintext);
        }
    }

    #[test]
    fn plaintext_ending_in_zero_bytes_survives_unpadding() {
        let (private, public) = pair();
        let plaintext = [7, 0, 0];
        let sealed = seal(&public, &plaintext, 8).expect("seal");
        assert_eq!(open(&private, &sealed).expect("open").as_slice(), plaintext);
    }

    /// The largest (direct-message) bucket, sealed and base64url-encoded
    /// into FCM's `payload` data field, fits FCM's 4096-byte data limit.
    #[test]
    fn dm_bucket_fits_the_fcm_data_limit() {
        const DM_BUCKET: usize = 1024;
        const FCM_MAX_DATA: usize = 4096;
        let (_, public) = pair();
        let sealed = seal(&public, &[0; DM_BUCKET], DM_BUCKET).expect("seal");
        let base64url_len = (sealed.len() * 4).div_ceil(3);
        assert!(
            base64url_len + "payload".len() <= FCM_MAX_DATA,
            "{base64url_len}"
        );
    }

    #[test]
    fn low_order_x25519_half_is_rejected_at_parse() {
        let (_, public) = pair();
        let mut bytes = public.as_bytes().to_vec();
        bytes[ML_KEM_PUBLIC_KEY_LEN..].fill(0);
        assert!(matches!(
            PushSealPublicKey::from_bytes(&bytes),
            Err(PushSealError::InvalidPublicKey)
        ));
    }

    #[test]
    fn every_seal_is_fresh() {
        let (_, public) = pair();
        assert_ne!(
            seal(&public, b"same", 16).expect("seal"),
            seal(&public, b"same", 16).expect("seal")
        );
    }

    #[test]
    fn plaintext_over_the_bucket_is_rejected() {
        let (_, public) = pair();
        assert_eq!(
            seal(&public, &[0; 17], 16),
            Err(PushSealError::PayloadTooLarge {
                len: 17,
                bucket: 16
            })
        );
    }

    #[test]
    fn tampering_with_any_part_fails_to_open() {
        let (private, public) = pair();
        let sealed = seal(&public, b"hello", 32).expect("seal");
        // ML-KEM ciphertext, X25519 ciphertext, AEAD body, tag.
        for at in [0, ML_KEM_CIPHERTEXT_LEN + 1, ENC_LEN + 1, sealed.len() - 1] {
            let mut tampered = sealed.clone();
            tampered[at] ^= 0x01;
            assert_eq!(
                open(&private, &tampered).map(|p| p.to_vec()),
                Err(PushSealError::Open),
                "byte {at}"
            );
        }
        assert_eq!(
            open(&private, &sealed[..OVERHEAD - 1]).map(|p| p.to_vec()),
            Err(PushSealError::Open)
        );
    }

    #[test]
    fn another_key_cannot_open() {
        let (_, public) = pair();
        let (other, _) = pair();
        let sealed = seal(&public, b"hello", 32).expect("seal");
        assert_eq!(
            open(&other, &sealed).map(|p| p.to_vec()),
            Err(PushSealError::Open)
        );
    }

    #[test]
    fn keys_round_trip_through_their_encodings() {
        let (private, public) = pair();
        assert_eq!(public.as_bytes().len(), PUBLIC_KEY_LEN);
        assert_eq!(private.as_bytes().len(), PRIVATE_KEY_LEN);
        let public = PushSealPublicKey::from_bytes(public.as_bytes()).expect("public");
        let private = PushSealPrivateKey::from_bytes(private.as_bytes()).expect("private");
        let sealed = seal(&public, b"stored", 16).expect("seal");
        assert_eq!(open(&private, &sealed).expect("open").as_slice(), b"stored");
    }

    #[test]
    fn malformed_keys_are_rejected() {
        assert_eq!(
            PushSealPublicKey::from_bytes(&[0; PUBLIC_KEY_LEN - 1]),
            Err(PushSealError::InvalidPublicKey)
        );
        assert!(PushSealPrivateKey::from_bytes(&[0; PRIVATE_KEY_LEN + 1]).is_err());
    }

    #[test]
    fn debug_never_prints_key_bytes() {
        let (private, public) = pair();
        assert_eq!(format!("{private:?}"), "PushSealPrivateKey(<redacted>)");
        assert_eq!(format!("{public:?}"), "PushSealPublicKey(<1216 bytes>)");
    }

    /// aws-lc-rs has no derandomized ML-KEM, so the draft's seed-based
    /// vectors cannot run; this pins the combiner's input order and label
    /// against a digest computed independently (Python `hashlib.sha3_256`).
    #[test]
    fn combiner_matches_an_independent_sha3_digest() {
        let bytes = |start: u8| (start..start + 32).collect::<Vec<u8>>();
        let shared = combiner(&bytes(0), &bytes(32), &bytes(64), &bytes(96));
        let hex: String = shared.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "0acca09f2fb739bc89668dbcd01ae5aebf9b72c6fe013297e3baa96854468491"
        );
    }

    #[test]
    fn non_zero_bytes_after_the_delimiter_fail_to_open() {
        // A body whose padding was not `0x02 0x00*` must not open, even
        // with a valid tag: seal one by hand with the derived key.
        let (private, public) = pair();
        let sealed = seal(&public, b"", 4).expect("seal");
        let (enc, _) = sealed.split_at(ENC_LEN);
        let (ct_m, ct_x) = enc.split_at(ML_KEM_CIPHERTEXT_LEN);
        let (sk_m, sk_x) = private.0.split_at(ML_KEM_PRIVATE_KEY_LEN);
        let ss_m = DecapsulationKey::new(&ML_KEM_768, sk_m)
            .expect("dk")
            .decapsulate(Ciphertext::from(ct_m))
            .expect("decap");
        let x = agreement::PrivateKey::from_private_key(&X25519, sk_x).expect("x25519");
        let ss_x = x25519_agree(&x, ct_x).expect("agree");
        let pk_x = x.compute_public_key().expect("pk");
        let (key, nonce) = key_schedule(&combiner(ss_m.as_ref(), &ss_x[..], ct_x, pk_x.as_ref()));
        for bad in [[0u8, 0, 0, 0, 0], [0x02, 0, 0, 1, 0], [0x01, 0, 0, 0, 0]] {
            let mut body = bad.to_vec();
            aead_key(&key[..])
                .expect("key")
                .seal_in_place_append_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::empty(),
                    &mut body,
                )
                .expect("seal");
            let forged = [enc, &body].concat();
            assert_eq!(
                open(&private, &forged).map(|p| p.to_vec()),
                Err(PushSealError::Open),
                "{bad:?}"
            );
        }
    }

    /// RFC 9180 key schedule against an independent computation of the
    /// spec's formulas (HKDF with the labels spelled out).
    #[test]
    fn key_schedule_matches_rfc9180_formulas() {
        let shared = [0x42u8; 32];
        let (key, nonce) = key_schedule(&shared);

        let extract =
            |salt: &[u8], data: &[u8]| hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, salt), data);
        let labeled = |label: &[u8], ikm: &[u8]| {
            let mut data = b"HPKE-v1HPKE\x64\x7a\x00\x01\x00\x02".to_vec();
            data.extend_from_slice(label);
            data.extend_from_slice(ikm);
            data
        };
        let psk_id_hash = extract(&[0; 32], &labeled(b"psk_id_hash", b""));
        let info_hash = extract(&[0; 32], &labeled(b"info_hash", b"urn:waddle:push:seal:0"));
        let mut context = vec![0u8];
        context.extend_from_slice(psk_id_hash.as_ref());
        context.extend_from_slice(info_hash.as_ref());
        let secret = extract(&shared, &labeled(b"secret", b""));
        let expand = |label: &[u8], len: u16| {
            let mut data = len.to_be_bytes().to_vec();
            data.extend_from_slice(&labeled(label, &context));
            data.push(1);
            extract(secret.as_ref(), &data).as_ref()[..usize::from(len)].to_vec()
        };
        assert_eq!(key.as_slice(), expand(b"key", 32).as_slice());
        assert_eq!(nonce.as_slice(), expand(b"base_nonce", 12).as_slice());
    }
}

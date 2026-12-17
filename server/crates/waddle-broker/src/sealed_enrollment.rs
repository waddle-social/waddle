//! Client-pinned Root Broker-Key-Signing Key (BKSK, ML-DSA-65), rotatable
//! hybrid Broker Encryption Subkeys (BESK, P-256 ECDH + ML-KEM-768), and
//! client-side envelope sealing (`P-256 ECDH-ES + ML-KEM-768 + HKDF-SHA256 +
//! AES-256-GCM`) decrypted solely at the broker.
//!
//! The hybrid KEM concatenates the ML-KEM-768 and P-256 ECDH shared secrets
//! into HKDF-SHA256; the HKDF info and AES-GCM AAD bind the algorithm token,
//! the full hybrid subkey public key and the full encapsulation (ephemeral
//! P-256 key and ML-KEM ciphertext), so the seal stays confidential while
//! either component holds.

use std::collections::HashMap;
use std::sync::RwLock;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{KeyPair, ParsedPublicKey, PqdsaKeyPair, ML_DSA_65, ML_DSA_65_SIGNING};
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use waddle_broker_core::identity::{AccountId, TenantId};
use zeroize::Zeroizing;

use crate::error::{CryptoError, SealError};
use crate::secret::SecretBytes;

/// Subkey algorithm token signed into every bundle (`SubkeyAlg::P256MlKem768`).
const SUBKEY_ALG: &[u8] = b"p256-mlkem768";
/// Seal algorithm token bound into every envelope AAD.
const SEAL_ALG: &[u8] = b"p256-mlkem768-hkdf-sha256-aes256gcm";

const P256_SEC1_LEN: usize = 65;
const ML_KEM_768_EK_LEN: usize = 1184;
const ML_KEM_768_CT_LEN: usize = 1088;
const ML_DSA_65_SIG_LEN: usize = 3309;
const ML_DSA_65_PUBLIC_LEN: usize = 1952;

/// Length of a hybrid BESK public key: P-256 SEC1 uncompressed point followed
/// by the ML-KEM-768 encapsulation key.
pub const HYBRID_SUBKEY_PUBLIC_LEN: usize = P256_SEC1_LEN + ML_KEM_768_EK_LEN;
/// Length of a hybrid encapsulation: ephemeral P-256 SEC1 uncompressed point
/// followed by the ML-KEM-768 ciphertext.
pub const HYBRID_ENCAPSULATION_LEN: usize = P256_SEC1_LEN + ML_KEM_768_CT_LEN;

fn encode_len_prefixed(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(total);
    for p in parts {
        let len = u32::try_from(p.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(p);
    }
    out
}

fn generate_p256_secret_key() -> Result<SecretKey, SealError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    let rng = SystemRandom::new();
    for _ in 0..8 {
        rng.fill(bytes.as_mut_slice())
            .map_err(|_| SealError::Crypto(CryptoError::RngFailure))?;
        if let Ok(sk) = SecretKey::from_slice(bytes.as_slice()) {
            return Ok(sk);
        }
    }
    Err(SealError::Crypto(CryptoError::RngFailure))
}

/// Uncompressed SEC1 encoding, matching [`P256_SEC1_LEN`].
fn p256_sec1(pk: &PublicKey) -> Vec<u8> {
    pk.to_sec1_point(false).as_bytes().to_vec()
}

/// Parses a fixed-length uncompressed SEC1 P-256 point.
fn parse_p256_sec1(bytes: &[u8]) -> Result<PublicKey, SealError> {
    if bytes.len() != P256_SEC1_LEN || bytes[0] != 0x04 {
        return Err(SealError::InvalidPublicKey);
    }
    PublicKey::from_sec1_bytes(bytes).map_err(|_| SealError::InvalidPublicKey)
}

/// Computes the 16-hex-char `root_kid = hex(SHA-256(root_public_key))[..16]`.
pub fn compute_root_kid(root_public_key: &[u8]) -> String {
    let digest = Sha256::digest(root_public_key);
    hex::encode(&digest[..8])
}

/// Signed rotatable Broker Encryption Subkey (BESK) bundle delivered over XMPP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedSubkeyBundle {
    pub trust_domain: String,
    pub root_kid: String,
    pub subkey_id: Uuid,
    pub key_epoch: u64,
    pub not_before_ms: i64,
    pub not_after_ms: i64,
    /// Hybrid public key: uncompressed SEC1 P-256 point (65 bytes) followed by
    /// the ML-KEM-768 encapsulation key (1184 bytes).
    pub subkey_public_key: Vec<u8>,
    /// ML-DSA-65 signature (3309 bytes) by the offline Root BKSK.
    pub root_signature: Vec<u8>,
}

impl SignedSubkeyBundle {
    /// Canonical length-prefixed TBS payload signed by the Root BKSK.
    pub fn to_be_signed(&self) -> Vec<u8> {
        encode_len_prefixed(&[
            b"waddle-broker-subkey-v2",
            self.trust_domain.as_bytes(),
            self.root_kid.as_bytes(),
            self.subkey_id.as_bytes(),
            SUBKEY_ALG,
            &self.subkey_public_key,
            &self.not_before_ms.to_be_bytes(),
            &self.not_after_ms.to_be_bytes(),
            &self.key_epoch.to_be_bytes(),
        ])
    }
}

/// Offline/HSM Root Broker-Key-Signing Key (BKSK) signer for issuing rotatable
/// subkey bundles.
pub struct RootBkskSigner {
    root_kid: String,
    key_pair: PqdsaKeyPair,
}

impl RootBkskSigner {
    pub fn generate() -> Result<Self, SealError> {
        let key_pair = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .map_err(|_| SealError::Crypto(CryptoError::RngFailure))?;
        let root_kid = compute_root_kid(key_pair.public_key().as_ref());
        Ok(Self { root_kid, key_pair })
    }

    pub fn root_kid(&self) -> &str {
        &self.root_kid
    }

    /// Raw ML-DSA-65 public key (1952 bytes) clients pin.
    pub fn public_key(&self) -> Vec<u8> {
        self.key_pair.public_key().as_ref().to_vec()
    }

    pub fn sign_subkey(
        &self,
        trust_domain: impl Into<String>,
        subkey_id: Uuid,
        key_epoch: u64,
        not_before_ms: i64,
        not_after_ms: i64,
        subkey_public_key: Vec<u8>,
    ) -> Result<SignedSubkeyBundle, SealError> {
        let mut bundle = SignedSubkeyBundle {
            trust_domain: trust_domain.into(),
            root_kid: self.root_kid.clone(),
            subkey_id,
            key_epoch,
            not_before_ms,
            not_after_ms,
            subkey_public_key,
            root_signature: Vec::new(),
        };
        let mut sig = vec![0u8; ML_DSA_65_SIG_LEN];
        let len = self
            .key_pair
            .sign(&bundle.to_be_signed(), &mut sig)
            .map_err(|_| SealError::Crypto(CryptoError::EncryptFailed))?;
        sig.truncate(len);
        bundle.root_signature = sig;
        Ok(bundle)
    }
}

/// Verified hybrid BESK public key.
struct HybridSubkeyPublic {
    ecdh: PublicKey,
    kem: EncapsulationKey,
}

impl HybridSubkeyPublic {
    fn parse(bytes: &[u8]) -> Result<Self, SealError> {
        if bytes.len() != HYBRID_SUBKEY_PUBLIC_LEN {
            return Err(SealError::InvalidPublicKey);
        }
        let (ecdh, kem) = bytes.split_at(P256_SEC1_LEN);
        Ok(Self {
            ecdh: parse_p256_sec1(ecdh)?,
            kem: EncapsulationKey::new(&ML_KEM_768, kem)
                .map_err(|_| SealError::InvalidPublicKey)?,
        })
    }
}

/// Client-side compile-time pinned Root BKSK keyset (supports 1–2 pinned roots
/// for zero-downtime root rollover + anti-rollback `key_epoch` tracking).
pub struct RootBkskPinSet {
    roots: HashMap<String, ParsedPublicKey>,
    last_seen_epoch: RwLock<u64>,
}

impl RootBkskPinSet {
    /// Builds a pin set from raw ML-DSA-65 root public keys.
    pub fn new(pinned_public_keys: &[Vec<u8>]) -> Result<Self, SealError> {
        let mut roots = HashMap::new();
        for pk in pinned_public_keys {
            // Raw keys only: an SPKI-wrapped pin would get a second root_kid.
            if pk.len() != ML_DSA_65_PUBLIC_LEN {
                return Err(SealError::InvalidPublicKey);
            }
            let parsed =
                ParsedPublicKey::new(&ML_DSA_65, pk).map_err(|_| SealError::InvalidPublicKey)?;
            roots.insert(compute_root_kid(pk), parsed);
        }
        Ok(Self {
            roots,
            last_seen_epoch: RwLock::new(0),
        })
    }

    /// Verifies `bundle` against the pinned root keyset, trust domain, validity
    /// window, and monotonic `key_epoch`. Rejects unsigned, wrong-root-signed,
    /// expired, rolled-back, or malformed subkeys.
    fn verify_subkey_bundle_key(
        &self,
        bundle: &SignedSubkeyBundle,
        expected_trust_domain: &str,
        now_ms: i64,
    ) -> Result<HybridSubkeyPublic, SealError> {
        let root = self
            .roots
            .get(&bundle.root_kid)
            .ok_or_else(|| SealError::UnknownRootKid(bundle.root_kid.clone()))?;

        if bundle.trust_domain != expected_trust_domain {
            return Err(SealError::TrustDomainMismatch);
        }
        if now_ms < bundle.not_before_ms || now_ms > bundle.not_after_ms {
            return Err(SealError::SubkeyValidityWindow);
        }
        root.verify_sig(&bundle.to_be_signed(), &bundle.root_signature)
            .map_err(|_| SealError::InvalidRootSignature)?;
        let subkey = HybridSubkeyPublic::parse(&bundle.subkey_public_key)?;

        let mut seen = self
            .last_seen_epoch
            .write()
            .map_err(|_| SealError::InvalidRootSignature)?;
        if bundle.key_epoch < *seen {
            return Err(SealError::SubkeyEpochRollback {
                seen: *seen,
                got: bundle.key_epoch,
            });
        }
        *seen = bundle.key_epoch;
        Ok(subkey)
    }

    /// Verifies `bundle`; see [`seal_credential_for_broker`] for sealing to it.
    pub fn verify_subkey_bundle(
        &self,
        bundle: &SignedSubkeyBundle,
        expected_trust_domain: &str,
        now_ms: i64,
    ) -> Result<(), SealError> {
        self.verify_subkey_bundle_key(bundle, expected_trust_domain, now_ms)
            .map(drop)
    }
}

/// Canonical context bound into client-to-broker sealed enrollment AAD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSealContext {
    pub trust_domain: String,
    pub tenant_id: TenantId,
    pub account_id: Option<AccountId>,
    pub provider: String,
    pub purpose: String,
    pub nonce: String,
    pub expires_at_ms: i64,
    pub version: u32,
}

impl ClientSealContext {
    fn encode_seal_aad(
        &self,
        subkey_id: Uuid,
        subkey_public_key: &[u8],
        encapsulation: &[u8],
    ) -> Vec<u8> {
        let account_str = self.account_id.map(|a| a.to_string()).unwrap_or_default();
        let version_str = self.version.to_string();
        let subkey_str = subkey_id.to_string();
        encode_len_prefixed(&[
            b"waddle-cred-seal-v2",
            SEAL_ALG,
            version_str.as_bytes(),
            self.trust_domain.as_bytes(),
            self.tenant_id.as_str().as_bytes(),
            account_str.as_bytes(),
            self.provider.as_bytes(),
            self.purpose.as_bytes(),
            self.nonce.as_bytes(),
            &self.expires_at_ms.to_be_bytes(),
            subkey_str.as_bytes(),
            subkey_public_key,
            encapsulation,
        ])
    }
}

/// Wire ciphertext sealed by the client to the broker's verified BESK subkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientSealedBlob {
    pub subkey_id: Uuid,
    /// Hybrid encapsulation: ephemeral uncompressed SEC1 P-256 point (65
    /// bytes) followed by the ML-KEM-768 ciphertext (1088 bytes).
    pub encapsulation: Vec<u8>,
    pub ciphertext: Vec<u8>,
}

fn derive_seal_cek_and_nonce(
    kem_secret: &[u8],
    ecdh_secret: &[u8],
    nonce_salt: &[u8],
    seal_aad: &[u8],
) -> Result<(Zeroizing<[u8; 32]>, [u8; 12]), SealError> {
    let mut ikm = Zeroizing::new(Vec::with_capacity(kem_secret.len() + ecdh_secret.len()));
    ikm.extend_from_slice(kem_secret);
    ikm.extend_from_slice(ecdh_secret);
    let hk = Hkdf::<Sha256>::new(Some(nonce_salt), &ikm);
    let mut info = Vec::with_capacity(b"waddle-cred-seal-key-v2".len() + seal_aad.len());
    info.extend_from_slice(b"waddle-cred-seal-key-v2");
    info.extend_from_slice(seal_aad);

    let mut okm = Zeroizing::new([0u8; 44]);
    hk.expand(&info, okm.as_mut_slice())
        .map_err(|_| SealError::Crypto(CryptoError::KdfFailed))?;
    let mut cek = Zeroizing::new([0u8; 32]);
    cek.copy_from_slice(&okm[..32]);
    let mut iv = [0u8; 12];
    iv.copy_from_slice(&okm[32..44]);
    Ok((cek, iv))
}

/// Client-side sealing: verifies `bundle` against `pins`, then performs
/// ephemeral `P-256` ECDH + `ML-KEM-768` encapsulation + `HKDF-SHA256` +
/// `AES-256-GCM` bound to `ctx`.
pub fn seal_credential_for_broker(
    pins: &RootBkskPinSet,
    bundle: &SignedSubkeyBundle,
    ctx: &ClientSealContext,
    plaintext: &SecretBytes,
    now_ms: i64,
) -> Result<ClientSealedBlob, SealError> {
    if ctx.expires_at_ms <= now_ms {
        return Err(SealError::EnvelopeExpired);
    }
    let broker_pk = pins.verify_subkey_bundle_key(bundle, &ctx.trust_domain, now_ms)?;

    let eph_sk = generate_p256_secret_key()?;
    let mut encapsulation = p256_sec1(&eph_sk.public_key());
    let ecdh = diffie_hellman(eph_sk.to_nonzero_scalar(), broker_pk.ecdh.as_affine());
    drop(eph_sk);
    let (kem_ct, kem_ss) = broker_pk
        .kem
        .encapsulate()
        .map_err(|_| SealError::Crypto(CryptoError::EncryptFailed))?;

    encapsulation.extend_from_slice(kem_ct.as_ref());
    let seal_aad = ctx.encode_seal_aad(bundle.subkey_id, &bundle.subkey_public_key, &encapsulation);
    let (cek, iv) = derive_seal_cek_and_nonce(
        kem_ss.as_ref(),
        &ecdh.raw_secret_bytes()[..],
        ctx.nonce.as_bytes(),
        &seal_aad,
    )?;

    let cipher = Aes256Gcm::new_from_slice(cek.as_slice())
        .map_err(|_| SealError::Crypto(CryptoError::EncryptFailed))?;
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(iv),
            Payload {
                msg: plaintext.as_bytes(),
                aad: &seal_aad,
            },
        )
        .map_err(|_| SealError::Crypto(CryptoError::EncryptFailed))?;

    Ok(ClientSealedBlob {
        subkey_id: bundle.subkey_id,
        encapsulation,
        ciphertext,
    })
}

/// Broker-side BESK subkey: P-256 ECDH secret, ML-KEM-768 decapsulation key and
/// the signed bundle that published them.
struct BrokerSubkey {
    ecdh: SecretKey,
    kem: DecapsulationKey,
    bundle: SignedSubkeyBundle,
}

/// Broker-side ring of rotatable hybrid encryption subkeys (BESK).
pub struct BrokerSubkeyRing {
    trust_domain: String,
    active_subkey_id: RwLock<Option<Uuid>>,
    subkeys: RwLock<HashMap<Uuid, BrokerSubkey>>,
}

impl BrokerSubkeyRing {
    pub fn new(trust_domain: impl Into<String>) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            active_subkey_id: RwLock::new(None),
            subkeys: RwLock::new(HashMap::new()),
        }
    }

    /// Generates a new rotatable BESK subkey, signs it with `root_signer`, and
    /// sets it as the active subkey for distribution over XMPP.
    pub fn rotate_subkey(
        &self,
        root_signer: &RootBkskSigner,
        key_epoch: u64,
        not_before_ms: i64,
        not_after_ms: i64,
    ) -> Result<SignedSubkeyBundle, SealError> {
        let ecdh = generate_p256_secret_key()?;
        let kem = DecapsulationKey::generate(&ML_KEM_768)
            .map_err(|_| SealError::Crypto(CryptoError::RngFailure))?;
        let kem_pub = kem
            .encapsulation_key()
            .and_then(|ek| ek.key_bytes())
            .map_err(|_| SealError::Crypto(CryptoError::RngFailure))?;
        let mut subkey_public_key = p256_sec1(&ecdh.public_key());
        subkey_public_key.extend_from_slice(kem_pub.as_ref());
        let subkey_id = Uuid::now_v7();
        let bundle = root_signer.sign_subkey(
            self.trust_domain.clone(),
            subkey_id,
            key_epoch,
            not_before_ms,
            not_after_ms,
            subkey_public_key,
        )?;

        let mut guard = self
            .subkeys
            .write()
            .map_err(|_| SealError::UnknownSubkey(subkey_id))?;
        guard.insert(
            subkey_id,
            BrokerSubkey {
                ecdh,
                kem,
                bundle: bundle.clone(),
            },
        );
        let mut active = self
            .active_subkey_id
            .write()
            .map_err(|_| SealError::UnknownSubkey(subkey_id))?;
        *active = Some(subkey_id);
        Ok(bundle)
    }

    pub fn active_bundle(&self) -> Option<SignedSubkeyBundle> {
        let active_id = *self.active_subkey_id.read().ok()?;
        let id = active_id?;
        let guard = self.subkeys.read().ok()?;
        guard.get(&id).map(|k| k.bundle.clone())
    }

    /// Permanently removes/retires an old subkey after its overlap grace window.
    pub fn retire_subkey(&self, subkey_id: Uuid) {
        if let Ok(mut guard) = self.subkeys.write() {
            guard.remove(&subkey_id);
        }
    }

    /// Unseals a client-sealed enrollment blob exclusively inside broker memory.
    pub fn unseal_client_envelope(
        &self,
        blob: &ClientSealedBlob,
        ctx: &ClientSealContext,
        now_ms: i64,
    ) -> Result<SecretBytes, SealError> {
        if ctx.expires_at_ms <= now_ms {
            return Err(SealError::EnvelopeExpired);
        }
        if blob.encapsulation.len() != HYBRID_ENCAPSULATION_LEN {
            return Err(SealError::InvalidPublicKey);
        }
        let (eph_sec1, kem_ct) = blob.encapsulation.split_at(P256_SEC1_LEN);
        let eph_pk = parse_p256_sec1(eph_sec1)?;

        let guard = self
            .subkeys
            .read()
            .map_err(|_| SealError::UnknownSubkey(blob.subkey_id))?;
        let subkey = guard
            .get(&blob.subkey_id)
            .ok_or(SealError::UnknownSubkey(blob.subkey_id))?;
        if now_ms < subkey.bundle.not_before_ms || now_ms > subkey.bundle.not_after_ms {
            return Err(SealError::SubkeyValidityWindow);
        }

        let ecdh = diffie_hellman(subkey.ecdh.to_nonzero_scalar(), eph_pk.as_affine());
        let kem_ss = subkey
            .kem
            .decapsulate(Ciphertext::from(kem_ct))
            .map_err(|_| SealError::Crypto(CryptoError::DecryptFailed))?;
        let seal_aad = ctx.encode_seal_aad(
            blob.subkey_id,
            &subkey.bundle.subkey_public_key,
            &blob.encapsulation,
        );
        drop(guard);
        let (cek, iv) = derive_seal_cek_and_nonce(
            kem_ss.as_ref(),
            &ecdh.raw_secret_bytes()[..],
            ctx.nonce.as_bytes(),
            &seal_aad,
        )?;

        let cipher = Aes256Gcm::new_from_slice(cek.as_slice())
            .map_err(|_| SealError::Crypto(CryptoError::DecryptFailed))?;
        let plaintext = cipher
            .decrypt(
                &Nonce::from(iv),
                Payload {
                    msg: blob.ciphertext.as_slice(),
                    aad: &seal_aad,
                },
            )
            .map_err(|_| SealError::Crypto(CryptoError::DecryptFailed))?;
        Ok(SecretBytes::new(plaintext)?)
    }
}

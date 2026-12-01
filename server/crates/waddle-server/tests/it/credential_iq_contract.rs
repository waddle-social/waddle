use std::sync::Arc;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use jid::Jid;
use jsonwebtoken::jwk::{
    AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters, Jwk, JwkSet,
    KeyAlgorithm, PublicKeyUse,
};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::EncodePrivateKey;
use p256::SecretKey;
use uuid::Uuid;
use waddle_broker::{
    build_device_enroll_pop_transcript, p256_jwk_thumbprint, seal_credential_for_broker,
    AuthProvenance, BrokerCustodyService, BrokerSubkeyRing, CellAssertedAdminFlags,
    ClientSealContext, ColonyBrokerClaims, ColonyJwtVerifier, ConfirmationClaim, DeviceKeyRegistry,
    Key256, KeyHierarchyService, LocalKmsProvider, RootBkskPinSet, RootBkskSigner, SecretBytes,
    SignedDeviceCommand, SignedSubkeyBundle,
};
use waddle_broker_core::identity::{AccountId, TenantId};
use waddle_server::credential_iq::{
    compute_revoke_payload_digest, stanza_to_xml, CredentialIqContext, CredentialIqHandler,
};
use waddle_xmpp::waddle_credential::{
    CredentialProtocolVersion, CredentialPurpose, CredentialRequest, CredentialResponse,
    CredentialStatus, CredentialStatusQuery, DeviceSignatureXml, EnrollCredentialRequest,
    EnrollDeviceRequest, IdpProofXml, MutatePolicyRequest, RevokeCredentialRequest,
    RotateCredentialRequest, SealAlg, SealedPayloadXml, SigningAlg,
};
use waddle_xmpp::Stanza;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

fn gen_p256_key() -> SecretKey {
    loop {
        let key = Key256::generate().expect("rng");
        if let Ok(sk) = SecretKey::from_slice(key.as_bytes()) {
            return sk;
        }
    }
}

fn make_jwk(kid: &str) -> (Jwk, EncodingKey) {
    let sk = gen_p256_key();
    let point = sk.public_key().to_encoded_point(false);
    let jwk = Jwk {
        common: CommonParameters {
            public_key_use: Some(PublicKeyUse::Signature),
            key_operations: None,
            key_algorithm: Some(KeyAlgorithm::ES256),
            key_id: Some(kid.to_owned()),
            x509_url: None,
            x509_chain: None,
            x509_sha1_fingerprint: None,
            x509_sha256_fingerprint: None,
        },
        algorithm: AlgorithmParameters::EllipticCurve(EllipticCurveKeyParameters {
            key_type: jsonwebtoken::jwk::EllipticCurveKeyType::EC,
            curve: EllipticCurve::P256,
            x: URL_SAFE_NO_PAD.encode(point.x().expect("x")),
            y: URL_SAFE_NO_PAD.encode(point.y().expect("y")),
        }),
    };
    let pem = sk.to_pkcs8_pem(p256::pkcs8::LineEnding::LF).expect("pkcs8");
    let enc = EncodingKey::from_ec_pem(pem.as_bytes()).expect("enc");
    (jwk, enc)
}

fn make_jwt(
    enc: &EncodingKey,
    acct: AccountId,
    tenant: &str,
    challenge: &str,
    jkt: Option<String>,
    admin: bool,
    now_s: u64,
) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("colony-k1".to_owned());
    let claims = ColonyBrokerClaims {
        iss: "https://colony.example.com".to_owned(),
        sub: acct.to_string(),
        aud: "urn:waddle:broker:example.com".to_owned(),
        exp: now_s + 120,
        nbf: now_s - 5,
        iat: now_s,
        jti: Uuid::now_v7().to_string(),
        tenant_id: tenant.to_owned(),
        challenge: challenge.to_owned(),
        cnf: jkt.map(|j| ConfirmationClaim { jkt: j }),
        waddle_roles: if admin {
            vec!["tenant_admin".to_owned()]
        } else {
            vec![]
        },
    };
    encode(&header, &claims, enc).expect("sign jwt")
}

struct RegressionFixture {
    handler: CredentialIqHandler,
    custody: Arc<BrokerCustodyService>,
    enc: EncodingKey,
    pins: RootBkskPinSet,
    bundle: SignedSubkeyBundle,
}

impl RegressionFixture {
    fn seal_for_iq(
        &self,
        tenant_id: &TenantId,
        account_id: Option<AccountId>,
        purpose: CredentialPurpose,
        nonce: &str,
        now_ms: i64,
        secret: &[u8],
    ) -> SealedPayloadXml {
        let seal_ctx = ClientSealContext {
            trust_domain: "example.com".to_owned(),
            tenant_id: tenant_id.clone(),
            account_id,
            provider: "openrouter".to_owned(),
            purpose: purpose.as_str().to_owned(),
            nonce: nonce.to_owned(),
            expires_at_ms: now_ms + 60_000,
            version: 1,
        };
        let blob = seal_credential_for_broker(
            &self.pins,
            &self.bundle,
            &seal_ctx,
            &SecretBytes::from_slice(secret).expect("secret"),
            now_ms,
        )
        .expect("seal");
        SealedPayloadXml {
            subkey_id: blob.subkey_id.to_string(),
            alg: SealAlg::P256EcdhHkdfSha256Aes256Gcm,
            ephemeral_key_b64: STANDARD.encode(&blob.ephemeral_public_sec1),
            ciphertext_b64: STANDARD.encode(&blob.ciphertext),
        }
    }
}

fn assert_iq_error_condition(reply: &Iq, expected: DefinedCondition) {
    match reply {
        Iq::Error { payload, error, .. } => {
            assert!(
                payload.is_none(),
                "credential IQ error must not echo payload"
            );
            assert_eq!(error.defined_condition, expected);
        }
        other => panic!("expected Iq::Error({expected:?}), got {other:?}"),
    }
}

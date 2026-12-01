use std::sync::Arc;

use jsonwebtoken::jwk::JwkSet;
use waddle_broker::{
    AuthProvenance, BrokerCustodyService, BrokerSubkeyRing, CellAssertedAdminFlags,
    ColonyJwtVerifier, DeviceKeyRegistry, KeyHierarchyService, LocalKmsProvider,
};
use waddle_broker_core::identity::{AccountId, TenantId};
use waddle_server::credential_iq::{CredentialIqContext, CredentialIqHandler};
use waddle_xmpp::waddle_credential::MAX_CREDENTIAL_IQ_BYTES;

const SECRET_SENTINEL: &str = "sk-waddle-malformed-xml-sentinel-cafe1234";

fn default_ctx() -> CredentialIqContext {
    CredentialIqContext {
        trust_domain: "example.com".to_owned(),
        caller_tenant_id: TenantId::parse("example.com").expect("tenant"),
        caller_account_id: AccountId::new_v4(),
        provenance: AuthProvenance::ExternalIdp,
        cell_admin_flags: CellAssertedAdminFlags::default(),
        expected_challenge: "chal-1".to_owned(),
        now_ms: 1_760_000_000_000,
    }
}

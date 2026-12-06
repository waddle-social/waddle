//! FFI test suite for the `urn:waddle:admin:*` XEP-0050 command
//! exports: typed wire mappings for the closed role/affiliation
//! domains and the exported methods' offline failure behavior. The
//! request/response wire shapes themselves are pinned by the shared
//! core suite (`waddle_xmpp_client::admin_commands::tests`).

use std::sync::Arc;

use crate::community_admin::{
    muc_affiliation_from_wire, muc_affiliation_wire, muc_role_from_wire, space_role_from_wire,
    space_role_wire, WaddleSpaceRole,
};
use crate::{
    WaddleAdminChannelsCreateArgs, WaddleAdminChannelsListArgs, WaddleAdminSpacesListArgs,
    WaddleClient, WaddleClientEvent, WaddleConfig, WaddleError, WaddleEventListener,
    WaddleMucAffiliation, WaddleMucRole,
};

struct NullListener;

impl WaddleEventListener for NullListener {
    fn on_event(&self, _event: WaddleClientEvent) {}
}

fn offline_client() -> Arc<WaddleClient> {
    Arc::new(WaddleClient {
        config: WaddleConfig {
            server_url: "wss://xmpp.waddle.test".to_string(),
            jid: "owner@waddle.test".to_string(),
            access_token: "token".to_string(),
            resource: "test".to_string(),
            resumable: true,
        },
        listener: Arc::new(Box::new(NullListener) as Box<dyn WaddleEventListener>),
        handle: tokio::sync::Mutex::new(None),
        inbox_query_gate: tokio::sync::Mutex::new(()),
        display_names: waddle_xmpp_client::DisplayNameDirectory::new(),
        services: tokio::sync::Mutex::default(),
        remote_spaces: Default::default(),
    })
}

#[test]
fn space_role_wire_round_trips() {
    for (role, wire) in [
        (WaddleSpaceRole::Owner, "owner"),
        (WaddleSpaceRole::Admin, "admin"),
        (WaddleSpaceRole::Member, "member"),
        (WaddleSpaceRole::None, "none"),
    ] {
        assert_eq!(space_role_wire(role), wire);
        assert_eq!(space_role_from_wire(wire).expect("round trip"), role);
    }
    assert_eq!(
        space_role_from_wire("moderator").unwrap_err(),
        WaddleError::MalformedResponse
    );
}

#[test]
fn affiliation_and_role_wire_mappings_are_typed() {
    assert_eq!(
        muc_affiliation_wire(WaddleMucAffiliation::Outcast),
        "outcast"
    );
    assert!(matches!(
        muc_affiliation_from_wire("owner").expect("parse"),
        WaddleMucAffiliation::Owner
    ));
    assert_eq!(
        muc_affiliation_from_wire("banned").unwrap_err(),
        WaddleError::MalformedResponse
    );
    assert!(matches!(
        muc_role_from_wire("moderator").expect("parse"),
        WaddleMucRole::Moderator
    ));
    assert_eq!(
        muc_role_from_wire("boss").unwrap_err(),
        WaddleError::MalformedResponse
    );
}

#[tokio::test]
async fn is_community_owner_is_false_offline() {
    // The probe is best-effort UI gating: every failure mode
    // (including no connection) must resolve to `false`, never hang
    // or error.
    assert!(!offline_client().is_community_owner(None).await);
}

#[tokio::test]
async fn admin_users_list_requires_connection() {
    assert_eq!(
        offline_client()
            .admin_users_list(None, Some(50), None, None)
            .await
            .unwrap_err(),
        WaddleError::NotConnected
    );
}

#[tokio::test]
async fn admin_v2_commands_require_connection() {
    let client = offline_client();
    assert_eq!(
        client
            .admin_spaces_list(WaddleAdminSpacesListArgs::default())
            .await
            .unwrap_err(),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .admin_channels_list(WaddleAdminChannelsListArgs::default())
            .await
            .unwrap_err(),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .admin_channels_kick(
                "general@muc.waddle.test".to_string(),
                "general@muc.waddle.test/mallory".to_string(),
                None,
                None,
            )
            .await
            .unwrap_err(),
        WaddleError::NotConnected
    );
    assert_eq!(
        client
            .admin_channels_delete("general@muc.waddle.test".to_string(), None)
            .await
            .unwrap_err(),
        WaddleError::NotConnected
    );
}

fn create_args(tenant_domain: Option<&str>) -> WaddleAdminChannelsCreateArgs {
    WaddleAdminChannelsCreateArgs {
        name: "general".to_string(),
        topic: None,
        channel_type: None,
        space_jid: None,
        space_node: None,
        is_public: None,
        members_only: None,
        federated: Some(true),
        tenant_domain: tenant_domain.map(str::to_string),
    }
}

#[tokio::test]
async fn admin_commands_validate_the_tenant_domain_before_sending() {
    let client = offline_client();
    // A bare domain of another tenant passes validation and then fails
    // only for want of a connection.
    assert_eq!(
        client
            .admin_channels_create(create_args(Some("rawkode.chat")))
            .await
            .unwrap_err(),
        WaddleError::NotConnected
    );
    // A JID is not a bare domain: nothing is sent.
    assert_eq!(
        client
            .admin_channels_create(create_args(Some("david@rawkode.chat")))
            .await
            .unwrap_err(),
        WaddleError::InvalidArgument
    );
    assert_eq!(
        client
            .admin_channels_delete(
                "general@muc.rawkode.chat".to_string(),
                Some("rawkode.chat/web".to_string()),
            )
            .await
            .unwrap_err(),
        WaddleError::InvalidArgument
    );
    // The ownership probe for an invalid tenant is simply false.
    assert!(
        !client
            .is_community_owner(Some("not a domain".to_string()))
            .await
    );
}

#[tokio::test]
async fn administered_tenants_requires_connection() {
    assert_eq!(
        offline_client().administered_tenants().await.unwrap_err(),
        WaddleError::NotConnected
    );
}

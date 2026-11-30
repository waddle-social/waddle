use super::ingress_support::IngressFixture;
use waddle_extensions::PluginId;
use waddle_server::ingress_uow::{
    ConfiguredPluginGrants, ExtensionGrantRepository as Grants, GrantAssertion,
    GrantAssertionFailure, IngressUowError,
};
use waddle_xmpp::auth::{ExtensionGrantId, ExtensionGrantRef, ExtensionGrantScope};

async fn exercise(fixture: IngressFixture) {
    let plugin = PluginId::try_new("grant-test").expect("plugin");
    let other = PluginId::try_new("other-plugin").expect("plugin");
    let room: jid::BareJid = "room@conference.example.com".parse().expect("room");
    let replacement: jid::BareJid = "new@conference.example.com".parse().expect("room");
    let mut configured = ConfiguredPluginGrants {
        plugin: plugin.clone(),
        can_send: true,
        provider_rooms: vec![room.clone()],
    };
    let mut tx = fixture.uow.begin().await.expect("transaction");
    let sync = Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        std::slice::from_ref(&configured),
    )
    .await
    .expect("sync");
    assert_eq!((sync.inserted, sync.revoked), (2, 0));
    let send = Grants::active_send_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &plugin,
    )
    .await
    .expect("lookup")
    .expect("send grant");
    let provider = Grants::active_room_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &plugin,
        &room,
    )
    .await
    .expect("lookup")
    .expect("room grant");
    assert_eq!(
        Grants::assert_grant(&mut tx, &send).await.expect("assert"),
        GrantAssertion::Asserted
    );
    assert_eq!(
        Grants::assert_grant(&mut tx, &provider)
            .await
            .expect("assert"),
        GrantAssertion::Asserted
    );
    assert_eq!(
        Grants::assert_requester(&mut tx, fixture.principal.bare_jid())
            .await
            .expect("requester"),
        GrantAssertion::Asserted
    );
    let missing = ExtensionGrantRef {
        grant_id: ExtensionGrantId::new(uuid::Uuid::new_v4()),
        ..send.clone()
    };
    assert_failure(
        Grants::assert_grant(&mut tx, &missing).await,
        GrantAssertionFailure::Missing,
    );
    let mismatch = ExtensionGrantRef {
        plugin: other.clone(),
        ..send.clone()
    };
    assert_failure(
        Grants::assert_grant(&mut tx, &mismatch).await,
        GrantAssertionFailure::Mismatch,
    );
    let mismatch = ExtensionGrantRef {
        scope: ExtensionGrantScope::ProviderRoom(replacement.clone()),
        ..provider.clone()
    };
    assert_failure(
        Grants::assert_grant(&mut tx, &mismatch).await,
        GrantAssertionFailure::Mismatch,
    );
    assert_failure(
        Grants::assert_requester(&mut tx, &"deleted@example.com".parse().expect("requester")).await,
        GrantAssertionFailure::RequesterGone,
    );
    let sync = Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        std::slice::from_ref(&configured),
    )
    .await
    .expect("idempotent sync");
    assert_eq!((sync.inserted, sync.revoked), (0, 0));
    configured.provider_rooms = vec![replacement.clone()];
    let sync = Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        std::slice::from_ref(&configured),
    )
    .await
    .expect("room change");
    assert_eq!((sync.inserted, sync.revoked), (1, 1));
    assert_failure(
        Grants::assert_grant(&mut tx, &provider).await,
        GrantAssertionFailure::Revoked,
    );
    assert!(Grants::active_room_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &plugin,
        &room
    )
    .await
    .expect("lookup")
    .is_none());
    configured.can_send = false;
    let sync = Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        std::slice::from_ref(&configured),
    )
    .await
    .expect("capability loss");
    assert_eq!(sync.revoked, 2);
    assert_failure(
        Grants::assert_grant(&mut tx, &send).await,
        GrantAssertionFailure::Revoked,
    );
    assert!(Grants::active_send_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &plugin
    )
    .await
    .expect("lookup")
    .is_none());
    configured.can_send = true;
    Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        std::slice::from_ref(&configured),
    )
    .await
    .expect("restore config");
    let renewed = Grants::active_send_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &plugin,
    )
    .await
    .expect("lookup")
    .expect("renewed");
    assert_ne!(renewed.grant_id, send.grant_id);
    let second = ConfiguredPluginGrants {
        plugin: other.clone(),
        can_send: true,
        provider_rooms: vec![],
    };
    Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &[configured.clone(), second.clone()],
    )
    .await
    .expect("add plugin");
    let sync = Grants::sync_configured(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &[second],
    )
    .await
    .expect("remove plugin");
    assert_eq!((sync.inserted, sync.revoked), (0, 2));
    assert!(Grants::active_send_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &other
    )
    .await
    .expect("other remains")
    .is_some());
    tx.commit().await.expect("commit");
    let mut tx = fixture.uow.begin().await.expect("new transaction");
    assert!(Grants::active_send_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &plugin
    )
    .await
    .expect("durable revocation")
    .is_none());
    assert!(Grants::active_send_grant(
        &mut tx,
        &"example.com".parse::<jid::DomainPart>().expect("tenant"),
        &other
    )
    .await
    .expect("durable grant")
    .is_some());
    tx.commit().await.expect("commit");
    fixture.close().await;
}

/// Each tenant's grants are its own: syncing one tenant's configuration
/// never revokes, renews or reads another's, and two tenants may each
/// hold a grant for the same plugin and room.
async fn tenant_scoped(fixture: IngressFixture) {
    let first: jid::DomainPart = "example.com".parse().expect("tenant");
    let second: jid::DomainPart = "other.test".parse().expect("tenant");
    let plugin = PluginId::try_new("grant-test").expect("plugin");
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let configured = ConfiguredPluginGrants {
        plugin: plugin.clone(),
        can_send: true,
        provider_rooms: vec![room.clone()],
    };
    let mut tx = fixture.uow.begin().await.expect("transaction");
    Grants::sync_configured(&mut tx, &first, std::slice::from_ref(&configured))
        .await
        .expect("first tenant");
    let first_send = Grants::active_send_grant(&mut tx, &first, &plugin)
        .await
        .expect("lookup")
        .expect("first tenant's send grant");
    assert!(
        Grants::active_send_grant(&mut tx, &second, &plugin)
            .await
            .expect("lookup")
            .is_none(),
        "one tenant's grant is not another's"
    );
    let sync = Grants::sync_configured(&mut tx, &second, &[])
        .await
        .expect("second tenant runs nothing");
    assert_eq!((sync.inserted, sync.revoked), (0, 0));
    let sync = Grants::sync_configured(&mut tx, &second, std::slice::from_ref(&configured))
        .await
        .expect("second tenant");
    assert_eq!((sync.inserted, sync.revoked), (2, 0));
    let sync = Grants::sync_configured(&mut tx, &second, &[])
        .await
        .expect("second tenant disables");
    assert_eq!((sync.inserted, sync.revoked), (0, 2));
    tx.commit().await.expect("commit");
    let mut tx = fixture.uow.begin().await.expect("new transaction");
    let kept = Grants::active_send_grant(&mut tx, &first, &plugin)
        .await
        .expect("lookup")
        .expect("the first tenant keeps its grant");
    assert_eq!(kept.grant_id, first_send.grant_id);
    assert!(Grants::active_room_grant(&mut tx, &first, &plugin, &room)
        .await
        .expect("lookup")
        .is_some());
    tx.commit().await.expect("commit");
    fixture.close().await;
}

/// A native requester is held on its canonical JID key, whatever case its
/// name was registered in.
async fn native_requester(fixture: IngressFixture) {
    fixture
        .execute("DELETE FROM users WHERE jid = 'romeo@example.com'", ())
        .await;
    fixture
        .execute(
            "INSERT INTO native_users (username, domain, jid_key, password_hash, salt, stored_key, server_key) VALUES (?, ?, ?, ?, ?, ?, ?)",
            waddle_server::db_params!["Romeo", "example.com", "romeo@example.com", "unused", "unused", vec![0_u8; 32], vec![0_u8; 32]],
        )
        .await;
    let mut tx = fixture.uow.begin().await.expect("transaction");
    assert_eq!(
        Grants::assert_requester(&mut tx, fixture.principal.bare_jid())
            .await
            .expect("requester"),
        GrantAssertion::Asserted
    );
    assert_failure(
        Grants::assert_requester(&mut tx, &"juliet@example.com".parse().expect("requester")).await,
        GrantAssertionFailure::RequesterGone,
    );
    tx.commit().await.expect("commit");
    fixture.close().await;
}

fn assert_failure(
    result: Result<GrantAssertion, IngressUowError>,
    expected: GrantAssertionFailure,
) {
    assert!(
        matches!(result, Err(IngressUowError::ExtensionGrantAssertionFailed(actual)) if actual == expected)
    );
}

#[tokio::test]
async fn sqlite_extension_grants_lifecycle() {
    exercise(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn postgres_extension_grants_lifecycle() {
    let Some(fixture) = IngressFixture::postgres("extension_grants").await else {
        return;
    };
    exercise(fixture).await;
}

#[tokio::test]
async fn sqlite_extension_grants_native_requester() {
    native_requester(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn postgres_extension_grants_native_requester() {
    let Some(fixture) = IngressFixture::postgres("extension_grants_native").await else {
        return;
    };
    native_requester(fixture).await;
}

#[tokio::test]
async fn sqlite_extension_grants_are_tenant_scoped() {
    tenant_scoped(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn postgres_extension_grants_are_tenant_scoped() {
    let Some(fixture) = IngressFixture::postgres("extension_grants_tenants").await else {
        return;
    };
    tenant_scoped(fixture).await;
}

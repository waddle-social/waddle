use super::{
    create_test_session, create_test_websocket_state, handle_xmpp_frame,
    managed_channel_permission_allowed, mpsc, register_test_connection, ConnectionPhase, Element,
    FromStr, FullJid, Object, ObjectType, Permission, Relation, ResolvedPrincipal, Session,
    Subject, Tuple, WriteTuple, WsConnState, XmppServiceDomains, DEPLOYMENT_SERVER_ID,
};

fn resolved(session: &Session) -> ResolvedPrincipal<'_> {
    ResolvedPrincipal::from_authenticated_session(session)
}

// #757: the MUC disco#info router compares a target's domain against
// `service_domains.muc`, so that value MUST equal the domain the MUC room
// registry is built from — the deployment-authoritative `WADDLE_MUC_DOMAIN`
// (and `WADDLE_SPACES_JID`), not a re-derived `muc.<domain>`. The remaining
// components have no override and are still derived from the base domain.
#[test]
fn service_domains_use_authoritative_muc_and_spaces_and_derive_the_rest() {
    let domains =
        XmppServiceDomains::new("waddle.social", "chat.waddle.social", "rooms.waddle.social");

    assert_eq!(domains.muc, "chat.waddle.social");
    assert_eq!(domains.spaces, "rooms.waddle.social");
    assert_eq!(domains.extensions, "extensions.waddle.social");
    assert_eq!(domains.push, "push.waddle.social");
    assert_eq!(domains.upload, "upload.waddle.social");
    assert_eq!(domains.community, "community.waddle.social");
}

/// The tenant of the fixture's MUC service, whose store decides its
/// channels.
fn muc_tenant(
    state: &crate::server::routes::websocket::WebSocketState,
) -> waddle_broker_core::identity::TenantId {
    state
        .deps
        .app_state
        .authz_tenant_for_domain(state.deps.service_domains.muc.as_str())
        .expect("the fixture's MUC service has a tenant")
}

#[tokio::test]
async fn extension_route_channel_permission_allows_bootstrap_chat_member() {
    let state = create_test_websocket_state().await;
    let session = create_test_session(state.as_ref(), "alice").await;

    assert!(
        !managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&session)),
            "chat",
            Permission::View,
        )
        .await
        .expect("initial permission check"),
        "server membership should be required before default chat policy applies"
    );

    state
        .deps
        .app_state
        .permission_actor
        .ask(WriteTuple {
            tuple: Tuple::new(
                Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
                Relation::new("member"),
                Subject::user(&session.user_jid),
            ),
        })
        .await
        .expect("server member tuple");

    let owner_session = create_test_session(state.as_ref(), "owner").await;
    state
        .deps
        .app_state
        .permission_actor
        .ask(WriteTuple {
            tuple: Tuple::new(
                Object::new(ObjectType::Server, DEPLOYMENT_SERVER_ID),
                Relation::new("owner"),
                Subject::user(&owner_session.user_jid),
            ),
        })
        .await
        .expect("server owner tuple");

    assert!(
        managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&session)),
            "chat",
            Permission::View,
        )
        .await
        .expect("chat permission check"),
        "default chat routes should inherit deployment membership"
    );
    assert!(
        managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&session)),
            "announcements",
            Permission::View,
        )
        .await
        .expect("announcements view permission check"),
        "default announcement route reads should inherit deployment membership"
    );
    assert!(
        managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&owner_session)),
            "chat",
            Permission::View,
        )
        .await
        .expect("owner chat permission check"),
        "default room membership policy must include deployment owners"
    );
    assert!(
        managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&owner_session)),
            "announcements",
            Permission::SendMessage,
        )
        .await
        .expect("owner announcements send permission check"),
        "deployment owners should be allowed to publish announcement extension state"
    );
    assert!(
        !managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&session)),
            "announcements",
            Permission::SendMessage,
        )
        .await
        .expect("announcements send permission check"),
        "announcement extension publishes still require owner permissions"
    );
    state
        .deps
        .app_state
        .permission_actor
        .ask(WriteTuple {
            tuple: Tuple::new(
                Object::new(ObjectType::Channel, "announcements"),
                Relation::new("writer"),
                Subject::user(&session.user_jid),
            ),
        })
        .await
        .expect("announcement writer tuple");
    assert!(
        !managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&session)),
            "announcements",
            Permission::SendMessage,
        )
        .await
        .expect("announcements writer permission check"),
        "announcement channel writer grants must not bypass server-owner write policy"
    );
    assert!(
        !managed_channel_permission_allowed(
            state.as_ref(),
            &muc_tenant(state.as_ref()),
            Some(resolved(&session)),
            "random",
            Permission::View,
        )
        .await
        .expect("random channel permission check"),
        "non-default channels still require channel permissions"
    );
}

/// RFC 6120 §8.3: a subscribe whose contact lookup fails is answered with a
/// retryable error instead of silence; the other subscription stanzas are
/// still dropped.
#[tokio::test]
async fn subscribe_contact_lookup_failure_answers_with_a_wait_error() {
    let state = create_test_websocket_state().await;
    let alice: FullJid = "alice@example.com/web".parse().expect("alice");
    let (tx, _rx) = mpsc::channel::<waddle_xmpp::registry::OutboundStanza>(16);
    let owner = register_test_connection(&state, &alice, tx).await;
    let mut conn = WsConnState::new();
    conn.phase = ConnectionPhase::ready(alice.clone(), false);
    conn.registry_owner = Some(owner);
    state
        .deps
        .app_state
        .db_pool
        .global()
        .guard()
        .await
        .expect("database")
        .execute("DROP TABLE native_users", crate::db_params![])
        .await
        .expect("break the account lookup");

    let frames = handle_xmpp_frame(
        r#"<presence xmlns="jabber:client" type="subscribe" id="sub-1" to="bob@example.com"/>"#,
        "example.com",
        &state,
        &mut conn,
    )
    .await;
    assert_eq!(frames.len(), 1, "{frames:?}");
    let reply = Element::from_str(&frames[0]).expect("presence reply");
    assert_eq!(reply.name(), "presence");
    assert_eq!(reply.attr("type"), Some("error"), "{reply:?}");
    assert_eq!(reply.attr("id"), Some("sub-1"), "{reply:?}");
    assert_eq!(reply.attr("from"), Some("bob@example.com"), "{reply:?}");
    let error = reply
        .get_child("error", "jabber:client")
        .expect("stanza error");
    assert_eq!(error.attr("type"), Some("wait"), "{reply:?}");
    assert!(
        error
            .get_child(
                "internal-server-error",
                "urn:ietf:params:xml:ns:xmpp-stanzas"
            )
            .is_some(),
        "{reply:?}"
    );

    let frames = handle_xmpp_frame(
        r#"<presence xmlns="jabber:client" type="subscribed" to="bob@example.com"/>"#,
        "example.com",
        &state,
        &mut conn,
    )
    .await;
    assert!(frames.is_empty(), "{frames:?}");
}

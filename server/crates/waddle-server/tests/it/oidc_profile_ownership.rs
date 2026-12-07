//! The identity provider owns a user's display name and picture.
//!
//! Before this rule, a client could self-publish an XEP-0084 avatar and
//! the server then stopped the OIDC sync from touching it (the retired
//! `user_avatar_source = 'user'` guard). These tests seed that legacy
//! state directly in storage, since clients can no longer create it, and
//! check that the OIDC publish chain overwrites or removes it.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use jid::BareJid;
use waddle_server::db::actor::DbExecute;
use waddle_server::profile::{
    ensure_pep_profile_published, FetchPolicy, NameIntent, PhotoIntent, ProfilePublishDeps,
    ProfileSource,
};
use waddle_server::test_support::WebSocketState;
use waddle_xmpp::pubsub::PubSubItem;
use waddle_xmpp::xep::xep0084::{
    build_avatar_data, build_avatar_metadata, AvatarInfo, NODE_AVATAR_DATA, NODE_AVATAR_METADATA,
};
use waddle_xmpp::xep::xep0292::{parse_vcard4, PEP_NODE_VCARD4};
use xmpp_parsers::minidom::Element;

const USER_ITEM_ID: &str = "user-self-published";

/// An account of the fixture's served (default) tenant, `example.com`: an
/// OIDC sign-in mints the account at the domain of the tenant it signed in
/// on, which this process serves.
fn alice() -> BareJid {
    "alice@example.com".parse().expect("valid jid")
}

/// A 1×1 PNG with a valid signature (the fetcher checks magic bytes).
fn tiny_png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89,
    ]
}

fn deps(state: &Arc<WebSocketState>) -> ProfilePublishDeps {
    ProfilePublishDeps {
        state: Arc::clone(state),
        // The avatar is served by wiremock over loopback HTTP.
        fetch_policy: FetchPolicy {
            block_non_global_ips: false,
            allow_http_for_tests: true,
            ..FetchPolicy::default()
        },
    }
}

/// Seed what a pre-change client self-publish left behind: avatar data
/// and metadata items it wrote, and the retired guard's `'user'` row.
async fn seed_user_published_avatar(state: &WebSocketState, owner: &BareJid) {
    let storage = &state.deps.protocol.pubsub_storage;
    let data = PubSubItem {
        id: Some(USER_ITEM_ID.to_string()),
        publisher: Some(owner.clone()),
        payload: Some(build_avatar_data("dXNlci1waWN0dXJl")),
    };
    storage
        .publish_item(owner, NODE_AVATAR_DATA, &data, Some(owner), true)
        .await
        .expect("seed avatar data");
    let info = AvatarInfo {
        id: USER_ITEM_ID.to_string(),
        mime_type: "image/png".to_string(),
        width: None,
        height: None,
        bytes: Some(12),
        url: None,
    };
    let metadata = PubSubItem {
        id: Some(USER_ITEM_ID.to_string()),
        publisher: Some(owner.clone()),
        payload: Some(build_avatar_metadata(&info)),
    };
    storage
        .publish_item(owner, NODE_AVATAR_METADATA, &metadata, Some(owner), true)
        .await
        .expect("seed avatar metadata");
    state
        .deps
        .app_state
        .db_pool
        .global_actor()
        .ask(DbExecute {
            sql: "INSERT INTO user_avatar_source (user_jid, source, updated_at) \
                  VALUES (?, 'user', '2026-01-01T00:00:00Z')"
                .to_string(),
            params: vec![owner.to_string().into()],
        })
        .await
        .expect("seed the retired user-managed row");
}

async fn latest_metadata(state: &WebSocketState, owner: &BareJid) -> (Option<String>, Element) {
    let items = state
        .deps
        .protocol
        .pubsub_storage
        .get_items(owner, NODE_AVATAR_METADATA, Some(1), &[])
        .await
        .expect("read metadata");
    let item = items.into_iter().next().expect("a metadata item");
    let payload = item
        .payload_xml
        .expect("metadata payload")
        .parse::<Element>()
        .expect("metadata xml");
    (Some(item.id), payload)
}

async fn serve_png() -> (wiremock::MockServer, url::Url) {
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(tiny_png()),
        )
        .mount(&mock)
        .await;
    let url = format!("{}/provider.png", mock.uri())
        .parse()
        .expect("mock url");
    (mock, url)
}

#[tokio::test]
async fn oidc_sync_overwrites_a_previously_user_published_avatar() {
    let state = waddle_server::test_support::websocket_state().await;
    let owner = alice();
    seed_user_published_avatar(&state, &owner).await;
    let (_mock, url) = serve_png().await;

    let outcome = ensure_pep_profile_published(
        &deps(&state),
        &owner,
        ProfileSource::Oidc {
            photo: PhotoIntent::SetFromUrl(url),
            name: NameIntent::Set("Alice Provider".to_string()),
        },
    )
    .await
    .expect("OIDC sync");

    let sha1 = outcome
        .photo_sha1_hex
        .clone()
        .expect("the provider picture MUST be published over the user's");
    assert!(outcome.published_avatar_data && outcome.published_avatar_metadata);
    let (id, metadata) = latest_metadata(&state, &owner).await;
    assert_eq!(id.as_deref(), Some(sha1.as_str()));
    assert!(
        metadata
            .children()
            .any(|info| info.attr("id") == Some(sha1.as_str())),
        "the metadata MUST advertise the provider picture: {metadata:?}"
    );

    let vcard4 = state
        .deps
        .protocol
        .pubsub_storage
        .get_items(&owner, PEP_NODE_VCARD4, Some(1), &[])
        .await
        .expect("read vcard4")
        .into_iter()
        .next()
        .and_then(|item| item.payload_xml)
        .expect("vcard4 published")
        .parse::<Element>()
        .expect("vcard4 xml");
    let vcard4 = parse_vcard4(&vcard4);
    assert_eq!(vcard4.full_name.as_deref(), Some("Alice Provider"));
    assert!(
        vcard4
            .photo_uri
            .as_deref()
            .is_some_and(|uri| uri.ends_with(&format!("item={sha1}"))),
        "the vCard4 photo MUST point at the provider picture: {vcard4:?}"
    );
}

#[tokio::test]
async fn oidc_sync_removes_a_previously_user_published_avatar_when_the_provider_has_none() {
    let state = waddle_server::test_support::websocket_state().await;
    let owner = alice();
    seed_user_published_avatar(&state, &owner).await;

    let outcome = ensure_pep_profile_published(
        &deps(&state),
        &owner,
        ProfileSource::Oidc {
            photo: PhotoIntent::Remove,
            name: NameIntent::Skip,
        },
    )
    .await
    .expect("OIDC sync");

    assert!(
        outcome.published_avatar_removal,
        "a provider without a picture MUST remove the user's: {outcome:?}"
    );
    let (_, metadata) = latest_metadata(&state, &owner).await;
    assert_eq!(
        metadata.children().count(),
        0,
        "XEP-0084 §4.3: the latest metadata is the empty removal shape: {metadata:?}"
    );
}

/// An address at no tenant this process serves is no tenant's: the publish
/// chain refuses rather than fall back to the default tenant's storage.
#[tokio::test]
async fn oidc_sync_refuses_an_account_at_no_served_tenant() {
    let state = waddle_server::test_support::websocket_state().await;
    let stranger: BareJid = "alice@unserved.example".parse().expect("valid jid");

    let outcome = ensure_pep_profile_published(
        &deps(&state),
        &stranger,
        ProfileSource::Oidc {
            photo: PhotoIntent::Remove,
            name: NameIntent::Set("Alice Elsewhere".to_string()),
        },
    )
    .await;

    assert!(
        outcome.is_err(),
        "an account at no served tenant MUST fail closed: {outcome:?}"
    );
    let default_items = state
        .deps
        .protocol
        .pubsub_storage
        .get_items(&stranger, PEP_NODE_VCARD4, Some(1), &[])
        .await
        .expect("read the deployment's vcard4");
    assert!(
        default_items.is_empty(),
        "nothing MUST reach the default tenant's storage: {default_items:?}"
    );
}

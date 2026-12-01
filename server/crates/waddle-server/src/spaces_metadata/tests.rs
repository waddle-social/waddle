//! Round-trip tests for the SQLite-backed [`SpacesMetadataStore`].

use jid::BareJid;

use crate::space_identity::SpaceNode;

use super::{DatabaseSpacesMetadataStore, SpaceMetadata, SpacesMetadataStore};

fn space_jid(local: &str) -> BareJid {
    format!("{local}@spaces.localhost")
        .parse()
        .expect("valid space JID")
}

fn service_jid() -> BareJid {
    "spaces.localhost".parse().expect("valid service JID")
}

fn other_service_jid() -> BareJid {
    "spaces.rawkode.chat".parse().expect("valid service JID")
}

fn space_jid_on(service: &str, local: &str) -> BareJid {
    format!("{local}@{service}")
        .parse()
        .expect("valid space JID")
}

fn metadata(
    space_jid: BareJid,
    name: &str,
    description: Option<&str>,
    icon_url: Option<&str>,
    created_at: i64,
    updated_at: i64,
) -> SpaceMetadata {
    let space_node = SpaceNode::from(space_jid.node().expect("space node").to_string());
    SpaceMetadata {
        space_jid,
        space_node,
        name: name.to_string(),
        description: description.map(str::to_string),
        icon_url: icon_url.map(str::to_string),
        created_at,
        updated_at,
    }
}

async fn fresh_store() -> DatabaseSpacesMetadataStore {
    DatabaseSpacesMetadataStore::open(Some("sqlite::memory:"))
        .await
        .expect("open in-memory spaces_metadata store")
}

#[tokio::test]
async fn upsert_then_get_round_trips_full_row() {
    let store = fresh_store().await;
    let row = metadata(
        space_jid("design"),
        "Design",
        Some("Shared design space"),
        Some("https://cdn.example/design.png"),
        1_700_000_000,
        1_700_000_000,
    );

    store.upsert(&row).await.expect("upsert");

    let fetched = store
        .get(&row.space_jid)
        .await
        .expect("get")
        .expect("row present after upsert");
    assert_eq!(fetched, row);

    let fetched_by_node = store
        .get_by_node(&service_jid(), &row.space_node)
        .await
        .expect("get_by_node")
        .expect("row present after upsert");
    assert_eq!(fetched_by_node, row);
}

#[tokio::test]
async fn upsert_overwrites_existing_row_and_updates_timestamp() {
    let store = fresh_store().await;
    let initial = metadata(
        space_jid("design"),
        "Design",
        Some("v1 desc"),
        Some("https://cdn.example/v1.png"),
        1_700_000_000,
        1_700_000_000,
    );
    store.upsert(&initial).await.expect("initial upsert");

    let updated = SpaceMetadata {
        name: "Design Studio".to_string(),
        description: Some("v2 desc".to_string()),
        icon_url: None,
        updated_at: 1_700_000_500,
        // created_at is left at its original value — admin V2 callers
        // pass through the existing value on update.
        ..initial.clone()
    };
    store.upsert(&updated).await.expect("re-upsert");

    let fetched = store
        .get(&initial.space_jid)
        .await
        .expect("get")
        .expect("row present after re-upsert");
    assert_eq!(fetched.name, "Design Studio");
    assert_eq!(fetched.description.as_deref(), Some("v2 desc"));
    assert!(fetched.icon_url.is_none(), "icon cleared on update");
    assert_eq!(fetched.updated_at, 1_700_000_500);
    assert_eq!(
        fetched.created_at, 1_700_000_000,
        "created_at preserved across overwrite"
    );
}

#[tokio::test]
async fn delete_returns_true_when_row_present() {
    let store = fresh_store().await;
    let row = metadata(
        space_jid("ops"),
        "Ops",
        None,
        None,
        1_700_000_000,
        1_700_000_000,
    );
    store.upsert(&row).await.expect("upsert");

    let removed = store.delete(&row.space_jid).await.expect("delete");
    assert!(removed, "delete returns true when a row was removed");
    let after = store.get(&row.space_jid).await.expect("get");
    assert!(after.is_none(), "row absent after delete");
}

#[tokio::test]
async fn delete_by_node_returns_true_when_row_present() {
    let store = fresh_store().await;
    let row = metadata(
        space_jid("ops"),
        "Ops",
        None,
        None,
        1_700_000_000,
        1_700_000_000,
    );
    store.upsert(&row).await.expect("upsert");

    let removed = store
        .delete_by_node(&service_jid(), &row.space_node)
        .await
        .expect("delete_by_node");
    assert!(
        removed,
        "delete_by_node returns true when a row was removed"
    );
    let after = store
        .get_by_node(&service_jid(), &row.space_node)
        .await
        .expect("get_by_node");
    assert!(after.is_none(), "row absent after delete_by_node");
}

#[tokio::test]
async fn delete_returns_false_when_row_absent() {
    let store = fresh_store().await;
    let removed = store
        .delete(&space_jid("ghost"))
        .await
        .expect("delete missing");
    assert!(!removed, "delete on missing row returns false");
}

#[tokio::test]
async fn get_returns_none_for_unknown_jid() {
    let store = fresh_store().await;
    let result = store.get(&space_jid("ghost")).await.expect("get");
    assert!(result.is_none(), "get returns None for unknown space JID");
}

#[tokio::test]
async fn list_returns_rows_in_created_at_ascending_order() {
    let store = fresh_store().await;
    let alpha = metadata(
        space_jid("alpha"),
        "Alpha",
        None,
        None,
        1_700_000_000,
        1_700_000_000,
    );
    let beta = metadata(
        space_jid("beta"),
        "Beta",
        None,
        None,
        1_700_000_100,
        1_700_000_100,
    );
    let gamma = metadata(
        space_jid("gamma"),
        "Gamma",
        None,
        None,
        1_700_000_200,
        1_700_000_200,
    );

    // Insert out of order to confirm ordering is by `created_at`, not by
    // physical insertion order.
    store.upsert(&beta).await.expect("upsert beta");
    store.upsert(&gamma).await.expect("upsert gamma");
    store.upsert(&alpha).await.expect("upsert alpha");

    let rows = store.list(&service_jid()).await.expect("list");
    assert_eq!(rows, vec![alpha, beta, gamma]);
}

#[tokio::test]
async fn list_on_empty_store_returns_empty_vec() {
    let store = fresh_store().await;
    let rows = store.list(&service_jid()).await.expect("list empty");
    assert!(rows.is_empty());
}

/// Two tenants' Spaces services each hold a Space of the same node name
/// (`general`); neither the node-keyed accessors nor the listing may mix
/// them.
async fn assert_services_keep_same_node_apart(store: &dyn SpacesMetadataStore) {
    let first = metadata(
        space_jid_on("spaces.localhost", "general"),
        "First General",
        Some("first"),
        None,
        1_700_000_000,
        1_700_000_000,
    );
    let second = metadata(
        space_jid_on("spaces.rawkode.chat", "general"),
        "Second General",
        Some("second"),
        None,
        1_700_000_100,
        1_700_000_100,
    );
    store.upsert(&first).await.expect("upsert first");
    store.upsert(&second).await.expect("upsert second");

    // Neither upsert replaced the other.
    assert_eq!(
        store
            .get_by_node(&service_jid(), &first.space_node)
            .await
            .expect("get first"),
        Some(first.clone())
    );
    assert_eq!(
        store
            .get_by_node(&other_service_jid(), &second.space_node)
            .await
            .expect("get second"),
        Some(second.clone())
    );
    assert_eq!(
        store.list(&service_jid()).await.expect("list first"),
        vec![first.clone()]
    );
    assert_eq!(
        store.list(&other_service_jid()).await.expect("list second"),
        vec![second.clone()]
    );

    // Updating one service's Space leaves the other's alone.
    let renamed = SpaceMetadata {
        name: "Renamed".to_string(),
        updated_at: 1_700_000_900,
        ..first.clone()
    };
    store.upsert(&renamed).await.expect("rename first");
    assert_eq!(
        store
            .get_by_node(&other_service_jid(), &second.space_node)
            .await
            .expect("get second after rename"),
        Some(second.clone())
    );

    // Deleting one service's node leaves the other's.
    assert!(store
        .delete_by_node(&service_jid(), &first.space_node)
        .await
        .expect("delete first"));
    assert!(store
        .get_by_node(&service_jid(), &first.space_node)
        .await
        .expect("get deleted first")
        .is_none());
    assert_eq!(
        store
            .get_by_node(&other_service_jid(), &second.space_node)
            .await
            .expect("get second after delete"),
        Some(second)
    );
    assert!(!store
        .delete_by_node(&service_jid(), &first.space_node)
        .await
        .expect("delete first again"));
}

#[tokio::test]
async fn database_store_keeps_same_node_on_two_services_apart() {
    let store = fresh_store().await;
    assert_services_keep_same_node_apart(&store).await;
}

#[tokio::test]
async fn in_memory_store_keeps_same_node_on_two_services_apart() {
    let store = super::InMemorySpacesMetadataStore::new();
    assert_services_keep_same_node_apart(&store).await;
}

#[tokio::test]
async fn initialize_owner_uses_the_supplied_database() {
    let database = crate::db::Database::in_memory("spaces-metadata-owner-test")
        .await
        .expect("create owner database");
    let store = DatabaseSpacesMetadataStore::initialize_owner(database)
        .await
        .expect("initialize exact owner database");

    assert_eq!(store.database().name(), "spaces-metadata-owner-test");
    let row = metadata(
        space_jid("design"),
        "Design",
        None,
        None,
        1_700_000_000,
        1_700_000_000,
    );
    store
        .upsert(&row)
        .await
        .expect("write owner-prepared table");
    assert_eq!(
        store.get(&row.space_jid).await.expect("read row"),
        Some(row)
    );
}

#[cfg(feature = "test-support")]
fn space_attach_url_with_database(base: &str, database: &str) -> String {
    let mut url = url::Url::parse(base).expect("PostgreSQL test URL");
    let retained: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "dbname" && key != "options")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
        .append_pair("dbname", database);
    url.to_string()
}

#[cfg(feature = "test-support")]
fn space_attach_url_with_schema(base: &str, schema: &str) -> String {
    space_attach_url_with_options(base, &format!("-c search_path={schema}"))
}

#[cfg(feature = "test-support")]
fn space_attach_url_with_role_and_schema(base: &str, role: &str, schema: &str) -> String {
    space_attach_url_with_options(base, &format!("-c role={role} -c search_path={schema}"))
}

#[cfg(feature = "test-support")]
fn space_attach_url_with_options(base: &str, options: &str) -> String {
    let mut url = url::Url::parse(base).expect("PostgreSQL test URL");
    let retained: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != "options")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(retained.iter().map(|(key, value)| (key, value)))
        .append_pair("options", options);
    url.to_string()
}

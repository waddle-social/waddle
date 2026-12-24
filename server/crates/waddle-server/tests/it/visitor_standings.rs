//! #3349: the bindings of visitors' standings in the owning tenant's
//! database, and the lineage a tenant's services keep to compare them with.

use jid::BareJid;
use waddle_broker_core::identity::TenantId;
use waddle_server::config::{LineageConfig, StorageConfig};
use waddle_server::db::lineage::LineageUuid;
use waddle_server::db::Database;
use waddle_server::server::tenant_storage::TenantStorage;
use waddle_server::visitor_standings::{
    BoundRoom, BoundStanding, StandingBinding, VisitorStandingStore,
};

const GENERAL: BoundRoom<'static> = BoundRoom {
    tenant: "a.example",
    channel: "general",
};

fn bob() -> BareJid {
    "bob@b.example".parse().expect("jid")
}

fn granted(standing: BoundStanding) -> StandingBinding {
    StandingBinding {
        standing,
        home: LineageUuid::new(),
    }
}

#[tokio::test]
async fn a_binding_belongs_to_one_account_in_one_room_of_one_tenant() {
    let db = Database::in_memory("bindings").await.expect("database");
    let store = VisitorStandingStore::new(db);
    let owner = granted(BoundStanding::Owner);
    assert!(store
        .replace(GENERAL, &bob(), None, Some(owner))
        .await
        .expect("bind"));

    assert_eq!(
        store.binding(GENERAL, &bob()).await.expect("read"),
        Some(owner)
    );
    let elsewhere = BoundRoom {
        channel: "other",
        ..GENERAL
    };
    let other_tenant = BoundRoom {
        tenant: "c.example",
        ..GENERAL
    };
    for room in [elsewhere, other_tenant] {
        assert_eq!(store.binding(room, &bob()).await.expect("read"), None);
    }
    let carol: BareJid = "carol@b.example".parse().expect("jid");
    assert_eq!(store.binding(GENERAL, &carol).await.expect("read"), None);

    // A later grant replaces the binding.
    let admin = granted(BoundStanding::Admin);
    assert!(store
        .replace(GENERAL, &bob(), Some(owner), Some(admin))
        .await
        .expect("rebind"));
    assert_eq!(
        store.of_room(GENERAL).await.expect("list"),
        vec![(bob(), admin)]
    );
}

/// The configuration lock is per process: another replica may grant again
/// between a revoke's read and its delete.
#[tokio::test]
async fn a_revoke_leaves_the_binding_of_a_later_grant() {
    let db = Database::in_memory("revoke").await.expect("database");
    let store = VisitorStandingStore::new(db);
    let first = granted(BoundStanding::Owner);
    assert!(store
        .replace(GENERAL, &bob(), None, Some(first))
        .await
        .expect("bind"));
    let later = granted(BoundStanding::Owner);
    assert!(store
        .replace(GENERAL, &bob(), Some(first), Some(later))
        .await
        .expect("again"));

    for stale in [None, Some(granted(BoundStanding::Admin))] {
        assert!(!store
            .replace(GENERAL, &bob(), Some(first), stale)
            .await
            .expect("stale"));
    }
    assert!(!store
        .replace(GENERAL, &bob(), None, Some(first))
        .await
        .expect("stale"));
    assert_eq!(
        store.binding(GENERAL, &bob()).await.expect("read"),
        Some(later)
    );
    assert!(store
        .replace(GENERAL, &bob(), Some(later), None)
        .await
        .expect("revoke"));
    assert_eq!(store.binding(GENERAL, &bob()).await.expect("read"), None);
}

#[tokio::test]
async fn an_unreadable_binding_is_an_error_and_not_a_missing_one() {
    let db = Database::in_memory("corrupt").await.expect("database");
    db.execute(
        "INSERT INTO visitor_standings \
         (tenant_id, scope_kind, scope_id, account, standing, home_lineage) \
         VALUES ('a.example', 'room', 'general', 'bob@b.example', 'owner', \
         'not-a-lineage-but-36-characters-long')",
    )
    .await
    .expect("seed");
    let store = VisitorStandingStore::new(db);
    assert!(store.binding(GENERAL, &bob()).await.is_err());
    assert!(store.of_room(GENERAL).await.is_err());
}

/// A tenant's lineage survives a restart, differs between tenants, and is
/// new when the tenant's data is.
#[tokio::test]
async fn a_tenants_services_keep_the_lineage_of_their_database() {
    let data = tempfile::tempdir().expect("data dir");
    let config = StorageConfig {
        data_dir: data.path().to_path_buf(),
    };
    let lineage = LineageConfig::from_vars([(
        "WADDLE_DEPLOYMENT_UUID",
        "6f9d3c3e-6f0e-4b57-9d8a-3f5f0f6f7a01",
    )])
    .expect("lineage config");
    let default_tenant = TenantId::parse("a.example").expect("tenant");
    let home = TenantId::parse("b.example").expect("tenant");
    let open = || async {
        let storage = TenantStorage::open(&config, &default_tenant, &lineage)
            .await
            .expect("open storage");
        let opened = storage.open_tenants([home.clone()]).await;
        let services = &opened.first().expect("an open tenant").1;
        let lineage = services.lineage().expect("a verified lineage");
        services.db.global().close().await.expect("close");
        lineage
    };
    let first = open().await;
    assert_eq!(open().await, first, "the same data keeps its lineage");
    for file in std::fs::read_dir(data.path()).expect("data dir") {
        let file = file.expect("file").path();
        if file
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("b.example.db"))
        {
            std::fs::remove_file(file).expect("remove the home's database");
        }
    }
    assert_ne!(open().await, first, "a recreated tenant is another one");
}

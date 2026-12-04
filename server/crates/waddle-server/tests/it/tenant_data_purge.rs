//! Per-tenant data purge: only an explicit `<tenantId>.purge` request deletes a
//! tenant's database and uploads, and only that tenant's. A tenant that just
//! leaves `WADDLE_TENANTS_DIR` keeps everything.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use jid::{BareJid, DomainPart};
use serde_json::json;
use tempfile::TempDir;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::server::tenant_purge::{
    TenantDataPurger, TenantPurgeRequest, TenantPurgeResult, TenantPurgeScope,
};
use waddle_server::server::tenant_routing::{
    reconcile_tenants_dir_once, ResolvedTenant, TenantHostResolver, TenantStorageProvisioner,
};
use waddle_server::server::tenant_services::{TenantServices, TenantServicesFactory};
use waddle_server::storage::{BlobStorage, LocalStorage};

const A: &str = "alpha.example";
// A different tenant whose id extends A's: neither a prefix scan of the
// database files nor of the blob keys may reach it.
const B: &str = "alpha.example.net";

fn default_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        TenantId::parse("waddle.social").expect("tenant id"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("ws url"),
        DomainPart::from_str("waddle.social").expect("domain"),
        DomainPart::from_str("muc.waddle.social").expect("muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("spaces jid"),
        Vec::new(),
    )
    .expect("default tenant")
}

fn id(raw: &str) -> TenantId {
    TenantId::parse(raw).expect("tenant id")
}

/// The production provisioner's shape: tenants stay open until evicted or
/// purged, and a purge hands the open database to the purger.
struct TestProvisioner {
    factory: TenantServicesFactory,
    purger: TenantDataPurger,
    open: Mutex<HashMap<TenantId, Arc<TenantServices>>>,
    results: Mutex<Vec<TenantPurgeResult>>,
}

impl TestProvisioner {
    fn services(&self, tenant: &str) -> Arc<TenantServices> {
        self.open
            .lock()
            .expect("open")
            .get(&id(tenant))
            .cloned()
            .expect("tenant is open")
    }

    fn results(&self) -> Vec<TenantPurgeResult> {
        self.results.lock().expect("results").clone()
    }
}

#[async_trait::async_trait]
impl TenantStorageProvisioner for TestProvisioner {
    async fn ensure_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()> {
        if self.open.lock().expect("open").contains_key(tenant_id) {
            return Ok(());
        }
        let services = Arc::new(self.factory.open(tenant_id).await?);
        self.open
            .lock()
            .expect("open")
            .insert(tenant_id.clone(), services);
        Ok(())
    }

    async fn evict_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()> {
        self.open.lock().expect("open").remove(tenant_id);
        Ok(())
    }

    async fn purge_tenant(
        &self,
        request: &TenantPurgeRequest,
    ) -> anyhow::Result<TenantPurgeResult> {
        let held = self.open.lock().expect("open").remove(&request.tenant_id);
        let result = self
            .purger
            .purge(request, held.as_ref().map(|services| services.db.global()))
            .await?;
        self.results.lock().expect("results").push(result.clone());
        Ok(result)
    }
}

struct Fixture {
    _temp: TempDir,
    tenants_dir: PathBuf,
    data_dir: PathBuf,
    uploads_dir: PathBuf,
    blobs: Arc<LocalStorage>,
    resolver: TenantHostResolver,
    provisioner: TestProvisioner,
}

impl Fixture {
    /// Two served tenants, each with a database row and uploads.
    async fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let tenants_dir = temp.path().join("tenants");
        let data_dir = temp.path().join("data");
        let uploads_dir = temp.path().join("uploads");
        std::fs::create_dir_all(&tenants_dir).expect("tenants dir");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        let blobs = Arc::new(LocalStorage::new(uploads_dir.clone()));
        let provisioner = TestProvisioner {
            factory: TenantServicesFactory::new(&data_dir),
            purger: TenantDataPurger::new(
                data_dir.clone(),
                Arc::clone(&blobs) as Arc<dyn BlobStorage>,
                id("waddle.social"),
            ),
            open: Mutex::new(HashMap::new()),
            results: Mutex::new(Vec::new()),
        };
        let (resolver, _) = TenantHostResolver::multi_tenant_isolated(default_tenant(), &[]);
        let fixture = Self {
            _temp: temp,
            tenants_dir,
            data_dir,
            uploads_dir,
            blobs,
            resolver,
            provisioner,
        };
        for tenant in [A, B] {
            fixture.write_manifest(tenant);
        }
        fixture.reload().await;
        for tenant in [A, B] {
            fixture.write_slot(tenant).await;
            for (slot, name) in [("s1", "f.txt"), ("s2", "g.txt")] {
                fixture
                    .blobs
                    .put(&format!("{tenant}/{slot}/{name}"), "x".into(), "text/plain")
                    .await
                    .expect("put blob");
            }
        }
        fixture
    }

    fn write_manifest(&self, tenant: &str) {
        let body = json!({"tenantId": tenant, "hostnames": [format!("chat.{tenant}")]});
        std::fs::write(
            self.tenants_dir.join(format!("{tenant}.json")),
            body.to_string(),
        )
        .expect("write manifest");
    }

    fn remove_manifest(&self, tenant: &str) {
        std::fs::remove_file(self.tenants_dir.join(format!("{tenant}.json")))
            .expect("remove manifest");
    }

    fn write_purge(&self, tenant: &str, uid: &str) {
        self.write_purge_body(
            tenant,
            &purge_body(tenant, uid, &["database", "uploads", "broker"]),
        );
    }

    fn write_purge_body(&self, file_tenant: &str, body: &serde_json::Value) {
        std::fs::write(
            self.tenants_dir.join(format!("{file_tenant}.purge")),
            body.to_string(),
        )
        .expect("write purge request");
    }

    async fn reload(&self) {
        // `None` forces a full pass whatever the directory digest.
        let _ = reconcile_tenants_dir_once(
            &self.tenants_dir,
            &mut None,
            &self.resolver,
            Some(&self.provisioner),
            None,
        )
        .await
        .expect("reload");
    }

    async fn write_slot(&self, tenant: &str) {
        let guard = self.provisioner.services(tenant).db.global().guard().await;
        guard
            .expect("guard")
            .execute(
                "INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, status, expires_at) VALUES ('slot', 'u@example.com', ?, 1, 'text/plain', 'pending', '2099-01-01T00:00:00Z')",
                vec![waddle_server::db::Value::from(format!("file-of-{tenant}"))],
            )
            .await
            .expect("insert slot");
    }

    async fn slot_filename(&self, tenant: &str) -> String {
        let guard = self
            .provisioner
            .services(tenant)
            .db
            .global()
            .guard()
            .await
            .expect("guard");
        let mut rows = guard
            .query("SELECT filename FROM upload_slots WHERE id = 'slot'", ())
            .await
            .expect("query");
        let row = rows.next().await.expect("row").expect("a slot row");
        row.get::<String>(0).expect("text column")
    }

    fn db_files_of(&self, tenant: &str) -> Vec<String> {
        names_in(&self.data_dir)
            .into_iter()
            .filter(|name| name.starts_with(&format!("{tenant}.db")))
            .collect()
    }

    fn blob_exists(&self, key: &str) -> bool {
        self.uploads_dir.join(key).exists()
    }

    fn record_path(&self, tenant: &str) -> PathBuf {
        self.data_dir.join("purged").join(format!("{tenant}.json"))
    }

    fn assert_untouched(&self, tenant: &str) {
        assert!(
            self.db_files_of(tenant).contains(&format!("{tenant}.db")),
            "{tenant} database file survives"
        );
        for key in ["s1/f.txt", "s2/g.txt"] {
            assert!(
                self.blob_exists(&format!("{tenant}/{key}")),
                "{tenant}/{key} survives"
            );
        }
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

fn purge_body(tenant: &str, uid: &str, scopes: &[&str]) -> serde_json::Value {
    json!({
        "apiVersion": "waddle.social/tenant-purge/v1",
        "tenantId": tenant,
        "tenantUid": uid,
        "requestedAt": "2026-01-01T00:00:00Z",
        "scopes": scopes,
        "openfgaStoreDeleted": true,
    })
}

#[tokio::test]
async fn purging_one_tenant_leaves_the_other_tenants_database_and_uploads_untouched() {
    let fx = Fixture::new().await;
    fx.assert_untouched(A);
    fx.assert_untouched(B);

    fx.remove_manifest(A);
    fx.write_purge(A, "uid-a-1");
    fx.reload().await;

    assert!(fx.db_files_of(A).is_empty(), "{:?}", fx.db_files_of(A));
    assert!(
        !fx.uploads_dir.join(A).exists(),
        "A's upload prefix is gone"
    );
    fx.assert_untouched(B);
    assert_eq!(fx.slot_filename(B).await, format!("file-of-{B}"));

    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fx.record_path(A)).expect("record")).expect("json");
    assert_eq!(record["tenantUid"], "uid-a-1");
    assert_eq!(record["blobsRemoved"], 2);
    assert_eq!(record["purged"], json!(["database", "uploads"]));
    assert_eq!(record["unsupported"], json!(["broker"]));
    assert!(!fx.record_path(B).exists());
}

#[tokio::test]
async fn a_tenant_removed_from_config_without_a_purge_request_keeps_its_data() {
    let fx = Fixture::new().await;
    fx.remove_manifest(A);
    fx.reload().await;
    fx.reload().await;

    fx.assert_untouched(A);
    fx.assert_untouched(B);
    assert!(!fx.data_dir.join("purged").exists());
    assert!(fx.provisioner.results().is_empty());
}

#[tokio::test]
async fn a_purge_is_idempotent_and_runs_once_per_tenant_uid() {
    let fx = Fixture::new().await;
    fx.remove_manifest(A);
    fx.write_purge(A, "uid-a-1");
    fx.reload().await;
    assert!(matches!(
        fx.provisioner.results().as_slice(),
        [TenantPurgeResult::Purged(_)]
    ));

    // Data of a later incarnation under the same prefix is not deleted by the
    // stale request of the first.
    fx.blobs
        .put(&format!("{A}/later/new.txt"), "x".into(), "text/plain")
        .await
        .expect("put");
    fx.reload().await;
    fx.reload().await;
    assert!(matches!(
        fx.provisioner.results().as_slice(),
        [
            TenantPurgeResult::Purged(_),
            TenantPurgeResult::AlreadyPurged,
            TenantPurgeResult::AlreadyPurged
        ]
    ));
    assert!(fx.blob_exists(&format!("{A}/later/new.txt")));
    fx.assert_untouched(B);

    // A new incarnation's own purge request does run.
    fx.write_purge(A, "uid-a-2");
    fx.reload().await;
    assert!(!fx.blob_exists(&format!("{A}/later/new.txt")));
}

#[tokio::test]
async fn a_purge_request_beside_a_manifest_deletes_nothing() {
    let fx = Fixture::new().await;
    fx.write_purge(A, "uid-a-1");
    fx.reload().await;
    fx.assert_untouched(A);
    fx.assert_untouched(B);
    assert!(fx.provisioner.results().is_empty());

    // Not even when the manifest is present but unusable.
    std::fs::write(fx.tenants_dir.join(format!("{A}.json")), "{ not json").expect("break");
    fx.reload().await;
    fx.assert_untouched(A);
}

#[tokio::test]
async fn ambiguous_purge_requests_delete_nothing() {
    let fx = Fixture::new().await;
    fx.remove_manifest(A);
    // Declares B but is the file for A.
    fx.write_purge_body(A, &purge_body(B, "uid", &["database", "uploads"]));
    fx.reload().await;
    fx.assert_untouched(A);
    fx.assert_untouched(B);

    let mut unknown_scope = purge_body(A, "uid", &["database", "everything"]);
    fx.write_purge_body(A, &unknown_scope);
    fx.reload().await;
    fx.assert_untouched(A);

    unknown_scope["scopes"] = json!([]);
    fx.write_purge_body(A, &unknown_scope);
    fx.reload().await;
    fx.assert_untouched(A);

    let mut wrong_version = purge_body(A, "uid", &["database"]);
    wrong_version["apiVersion"] = json!("waddle.social/tenant-purge/v2");
    fx.write_purge_body(A, &wrong_version);
    fx.reload().await;
    fx.assert_untouched(A);
    fx.assert_untouched(B);
    assert!(fx.provisioner.results().is_empty());
}

#[tokio::test]
async fn the_default_tenant_is_never_purged() {
    let fx = Fixture::new().await;
    fx.write_purge_body(
        "waddle.social",
        &purge_body("waddle.social", "uid", &["database", "uploads"]),
    );
    fx.reload().await;
    assert!(fx
        .db_files_of("waddle.social")
        .contains(&"waddle.social.db".to_owned()));
    assert!(fx.provisioner.results().is_empty());
}

#[tokio::test]
async fn a_failed_purge_records_nothing_and_is_retried() {
    let fx = Fixture::new().await;
    fx.remove_manifest(A);
    // A directory where a database sidecar belongs makes the deletion refuse.
    std::fs::create_dir(fx.data_dir.join(format!("{A}.db-journal"))).expect("poison");
    fx.write_purge(A, "uid-a-1");
    fx.reload().await;
    assert!(!fx.record_path(A).exists(), "no record of a failed purge");
    assert!(fx.resolver.reload_retry_pending(), "the failure is retried");
    assert!(fx.provisioner.results().is_empty());
    fx.assert_untouched(B);

    std::fs::remove_dir(fx.data_dir.join(format!("{A}.db-journal"))).expect("unpoison");
    fx.resolver.expire_reload_backoff();
    fx.reload().await;
    assert!(fx.record_path(A).exists());
    assert!(fx.db_files_of(A).is_empty());
    fx.assert_untouched(B);
}

#[test]
fn purge_requests_parse_only_in_their_documented_shape() {
    let ok = purge_body(A, "uid-1", &["database", "uploads", "broker"]).to_string();
    let request = TenantPurgeRequest::parse(A, ok.as_bytes()).expect("valid");
    assert_eq!(request.tenant_id, id(A));
    assert_eq!(
        request.scopes,
        [
            TenantPurgeScope::Database,
            TenantPurgeScope::Uploads,
            TenantPurgeScope::Broker
        ]
    );
    assert!(TenantPurgeRequest::parse(B, ok.as_bytes()).is_err());
    let bad_uid = purge_body(A, "../etc", &["database"]).to_string();
    assert!(TenantPurgeRequest::parse(A, bad_uid.as_bytes()).is_err());
}

#[tokio::test]
async fn blob_prefix_deletion_refuses_anything_but_a_whole_segment_prefix() {
    let temp = TempDir::new().expect("tempdir");
    let blobs = LocalStorage::new(temp.path().join("uploads"));
    blobs
        .put("keep.example/s/f.txt", "x".into(), "text/plain")
        .await
        .expect("put");
    for unsafe_prefix in [
        "",
        "/",
        "keep.example",
        "../",
        "a/../keep.example/",
        "a//b/",
        "./",
    ] {
        assert!(
            blobs.delete_prefix(unsafe_prefix).await.is_err(),
            "{unsafe_prefix:?} is refused"
        );
    }
    assert_eq!(blobs.delete_prefix("keep.exa/").await.expect("missing"), 0);
    assert!(blobs.get("keep.example/s/f.txt").await.is_ok());
    assert_eq!(
        blobs.delete_prefix("keep.example/").await.expect("delete"),
        1
    );
    assert_eq!(
        blobs.delete_prefix("keep.example/").await.expect("again"),
        0
    );
}

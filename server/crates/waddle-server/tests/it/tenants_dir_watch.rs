//! `WADDLE_TENANTS_DIR` reload is driven by filesystem events, reads only the
//! manifests that changed and provisions only the tenants whose manifest
//! changed, with a slow full resync and a poll as the fallbacks.

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::http::{header, HeaderMap};
use jid::{BareJid, DomainPart};
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::server::tenancy_bootstrap::ManifestScanner;
use waddle_server::server::tenant_routing::{
    spawn_tenants_dir_reloader_with, ResolvedTenant, TenantHostResolver, TenantStorageProvisioner,
    TenantsReloaderConfig,
};

const DEFAULT: &str = "waddle.social";

fn default_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        TenantId::parse(DEFAULT).expect("tenant id"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("ws url"),
        DomainPart::from_str(DEFAULT).expect("domain"),
        DomainPart::from_str("muc.waddle.social").expect("muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("spaces jid"),
        waddle_server::server::tenant_admins::TenantAdmins::none(
            &DomainPart::from_str(DEFAULT).expect("domain"),
        ),
    )
    .expect("default tenant")
}

fn manifest_json(tenant: &str, host: &str) -> String {
    json!({"tenantId": tenant, "admins": [format!("admin@{tenant}")], "hostnames": [host]})
        .to_string()
}

fn write(dir: &Path, file: &str, tenant: &str, host: &str) {
    std::fs::write(dir.join(file), manifest_json(tenant, host)).expect("write manifest");
}

fn host_tenant(resolver: &TenantHostResolver, host: &str) -> Option<String> {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, host.parse().expect("host header"));
    resolver
        .resolve_request(&headers, &"/".parse().expect("uri"))
        .ok()
        .map(|tenant| tenant.tenant_id.to_string())
}

/// Records which tenants were provisioned and evicted, and how often.
#[derive(Default)]
struct Recorder {
    ensured: Mutex<HashMap<String, usize>>,
    evicted: Mutex<Vec<String>>,
}

impl Recorder {
    fn ensured(&self, tenant: &str) -> usize {
        self.ensured
            .lock()
            .expect("lock")
            .get(tenant)
            .copied()
            .unwrap_or(0)
    }
    fn evicted(&self, tenant: &str) -> bool {
        self.evicted
            .lock()
            .expect("lock")
            .iter()
            .any(|evicted| evicted == tenant)
    }
}

#[async_trait::async_trait]
impl TenantStorageProvisioner for Recorder {
    async fn ensure_tenant(&self, tenant: &ResolvedTenant) -> anyhow::Result<()> {
        *self
            .ensured
            .lock()
            .expect("lock")
            .entry(tenant.tenant_id.to_string())
            .or_default() += 1;
        Ok(())
    }
    async fn evict_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<()> {
        self.evicted
            .lock()
            .expect("lock")
            .push(tenant_id.to_string());
        Ok(())
    }
}

struct Harness {
    resolver: Arc<TenantHostResolver>,
    recorder: Arc<Recorder>,
    stop: CancellationToken,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn config(poll: Duration) -> TenantsReloaderConfig {
    TenantsReloaderConfig {
        debounce: Duration::from_millis(150),
        max_debounce: Duration::from_millis(1500),
        poll_interval: poll,
        // Events must be what drives these tests, not the safety nets.
        resync_interval: Duration::from_secs(3600),
        retry_interval: Duration::from_secs(3600),
    }
}

fn start(dir: &Path, config: TenantsReloaderConfig) -> Harness {
    let resolver =
        Arc::new(TenantHostResolver::multi_tenant(default_tenant(), &[]).expect("resolver"));
    let recorder = Arc::new(Recorder::default());
    let stop = CancellationToken::new();
    drop(spawn_tenants_dir_reloader_with(
        config,
        dir.to_path_buf(),
        None,
        Arc::clone(&resolver),
        Some(Arc::clone(&recorder) as Arc<dyn TenantStorageProvisioner>),
        None,
        stop.clone(),
    ));
    Harness {
        resolver,
        recorder,
        stop,
    }
}

async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Give the watcher time to install before the first change.
async fn settle_start() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

#[tokio::test]
async fn a_manifest_added_changed_and_removed_is_applied_from_events() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    let harness = start(dir, config(Duration::from_secs(3600)));
    settle_start().await;

    write(dir, "one.example.json", "one.example", "chat.one.example");
    eventually("the added tenant", || {
        host_tenant(&harness.resolver, "chat.one.example").as_deref() == Some("one.example")
    })
    .await;
    assert_eq!(harness.recorder.ensured("one.example"), 1);

    write(dir, "one.example.json", "one.example", "new.one.example");
    eventually("the changed manifest", || {
        host_tenant(&harness.resolver, "new.one.example").as_deref() == Some("one.example")
    })
    .await;
    assert_eq!(host_tenant(&harness.resolver, "chat.one.example"), None);

    std::fs::remove_file(dir.join("one.example.json")).expect("remove");
    eventually("the removed tenant", || {
        host_tenant(&harness.resolver, "new.one.example").is_none()
    })
    .await;
    eventually("its eviction", || harness.recorder.evicted("one.example")).await;
}

#[tokio::test]
async fn a_kubernetes_data_symlink_swap_is_applied() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    // The layout of a projected ConfigMap: files are symlinks through
    // `..data`, itself a symlink to a timestamped directory.
    let v1 = dir.join("..2026_01_01_v1");
    std::fs::create_dir(&v1).expect("v1");
    write(&v1, "one.example.json", "one.example", "chat.one.example");
    write(&v1, "two.example.json", "two.example", "chat.two.example");
    std::os::unix::fs::symlink("..2026_01_01_v1", dir.join("..data")).expect("data link");
    for file in ["one.example.json", "two.example.json"] {
        std::os::unix::fs::symlink(format!("..data/{file}"), dir.join(file)).expect("file link");
    }
    let harness = start(dir, config(Duration::from_secs(3600)));
    settle_start().await;

    // The kubelet writes a new timestamped directory with every file and
    // renames a new `..data` link over the old one.
    let swap = |version: &str, two_host: &str| {
        let next = dir.join(format!("..2026_01_01_{version}"));
        std::fs::create_dir(&next).expect("next dir");
        write(&next, "one.example.json", "one.example", "chat.one.example");
        write(&next, "two.example.json", "two.example", two_host);
        std::os::unix::fs::symlink(next.file_name().expect("name"), dir.join("..data_tmp"))
            .expect("tmp link");
        std::fs::rename(dir.join("..data_tmp"), dir.join("..data")).expect("swap");
    };
    swap("v2", "moved.two.example");
    eventually("the first swap", || {
        host_tenant(&harness.resolver, "moved.two.example").as_deref() == Some("two.example")
    })
    .await;
    assert_eq!(
        host_tenant(&harness.resolver, "chat.one.example").as_deref(),
        Some("one.example")
    );
    assert_eq!(harness.recorder.ensured("one.example"), 1);
    assert_eq!(harness.recorder.ensured("two.example"), 1);

    // A second swap rewrites every file, but only `two` differs.
    swap("v3", "again.two.example");
    eventually("the second swap", || {
        host_tenant(&harness.resolver, "again.two.example").as_deref() == Some("two.example")
    })
    .await;
    assert_eq!(harness.recorder.ensured("one.example"), 1);
    assert_eq!(harness.recorder.ensured("two.example"), 2);
}

#[tokio::test]
async fn a_burst_of_writes_is_coalesced_into_few_passes() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    let harness = start(dir, config(Duration::from_secs(3600)));
    settle_start().await;

    for round in 0..25 {
        write(
            dir,
            "one.example.json",
            "one.example",
            &format!("r{round}.one.example"),
        );
    }
    eventually("the last write", || {
        host_tenant(&harness.resolver, "r24.one.example").as_deref() == Some("one.example")
    })
    .await;
    let provisioned = harness.recorder.ensured("one.example");
    assert!(
        (1..=3).contains(&provisioned),
        "25 writes in a burst provisioned the tenant {provisioned} times"
    );
}

#[tokio::test]
async fn an_unchanged_tenant_is_not_provisioned_again() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    let harness = start(dir, config(Duration::from_secs(3600)));
    settle_start().await;

    write(dir, "a.example.json", "a.example", "chat.a.example");
    write(dir, "b.example.json", "b.example", "chat.b.example");
    eventually("both tenants", || {
        host_tenant(&harness.resolver, "chat.a.example").is_some()
            && host_tenant(&harness.resolver, "chat.b.example").is_some()
    })
    .await;

    write(dir, "b.example.json", "b.example", "moved.b.example");
    eventually("b's change", || {
        host_tenant(&harness.resolver, "moved.b.example").is_some()
    })
    .await;
    write(dir, "c.example.json", "c.example", "chat.c.example");
    eventually("c", || {
        host_tenant(&harness.resolver, "chat.c.example").is_some()
    })
    .await;

    assert_eq!(harness.recorder.ensured("a.example"), 1);
    assert_eq!(harness.recorder.ensured("b.example"), 2);
    assert_eq!(harness.recorder.ensured("c.example"), 1);
}

#[tokio::test]
async fn polling_takes_over_when_the_directory_cannot_be_watched() {
    let temp = TempDir::new().expect("tempdir");
    // The directory does not exist yet (no ConfigMap mounted): it cannot be
    // watched, so the reloader polls.
    let dir = temp.path().join("tenants");
    let harness = start(&dir, config(Duration::from_millis(100)));
    tokio::time::sleep(Duration::from_millis(300)).await;

    std::fs::create_dir(&dir).expect("mount");
    write(&dir, "one.example.json", "one.example", "chat.one.example");
    eventually("the polled tenant", || {
        host_tenant(&harness.resolver, "chat.one.example").as_deref() == Some("one.example")
    })
    .await;
    assert_eq!(harness.recorder.ensured("one.example"), 1);
}

fn age(path: &Path) {
    let old = SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open")
        .set_modified(old)
        .expect("set mtime");
}

#[tokio::test]
async fn a_scan_reads_only_the_files_that_changed() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write(dir, "a.example.json", "a.example", "chat.a.example");
    write(dir, "b.example.json", "b.example", "chat.b.example");
    age(&dir.join("a.example.json"));
    age(&dir.join("b.example.json"));

    let mut scanner = ManifestScanner::default();
    let first = scanner.scan(dir, false).await.expect("scan").expect("dir");
    assert_eq!(first.files_read, 2);
    let digest = first.digest;

    let second = scanner.scan(dir, false).await.expect("scan").expect("dir");
    assert_eq!(second.files_read, 0, "nothing changed");
    assert_eq!(second.digest, digest);

    write(dir, "b.example.json", "b.example", "moved.b.example");
    age(&dir.join("b.example.json"));
    let third = scanner.scan(dir, false).await.expect("scan").expect("dir");
    assert_eq!(third.files_read, 1, "only b changed");
    assert_ne!(third.digest, digest);
    let set = third.into_set();
    assert_eq!(set.manifests.len(), 2);
    assert_eq!(set.spec_digests.len(), 2);

    let full = scanner.scan(dir, true).await.expect("scan").expect("dir");
    assert_eq!(full.files_read, 2, "a full scan trusts nothing");

    std::fs::remove_file(dir.join("a.example.json")).expect("remove");
    let removed = scanner.scan(dir, false).await.expect("scan").expect("dir");
    assert_eq!(removed.into_set().manifests.len(), 1);
}

#[tokio::test]
async fn a_freshly_written_file_is_read_again_next_scan() {
    let temp = TempDir::new().expect("tempdir");
    let dir = temp.path();
    write(dir, "a.example.json", "a.example", "chat.a.example");
    let mut scanner = ManifestScanner::default();
    scanner.scan(dir, false).await.expect("scan");
    // Its mtime is too recent to tell a rewrite of the same size apart.
    let again = scanner.scan(dir, false).await.expect("scan").expect("dir");
    assert_eq!(again.files_read, 1);
}

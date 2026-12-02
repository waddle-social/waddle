use super::{
    get_upload_slot, max_upload_size_from_env_value, router, upload_size_to_i64, AppState, Arc,
    StatusCode, UploadState, DEFAULT_MAX_UPLOAD_SIZE, MAX_DATABASE_UPLOAD_SIZE,
};
use crate::db::{DatabaseConfig, DatabasePool, MigrationRunner, PoolConfig};
use crate::permissions::PermissionActor;
use crate::server::AppStateDeps;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use kameo::actor::Spawn;
use std::str::FromStr;
use tower::ServiceExt;
use waddle_xmpp::muc::room_registry_actor::RoomRegistryActor;
use waddle_xmpp::pubsub::InMemoryPubSubStorage;
use waddle_xmpp::xep::xep0421::OccupantIdSecret;

async fn create_test_upload_state() -> (Arc<UploadState>, std::path::PathBuf) {
    create_test_upload_state_with(None).await
}

/// Two tenants, `tenant-a.test` and `tenant-b.test`, behind a strict
/// multi-tenant resolver; the default tenant is `example.com`.
async fn create_two_tenant_upload_state() -> (Arc<UploadState>, std::path::PathBuf) {
    let manifest = |tenant: &str| -> crate::server::tenancy_bootstrap::TenantManifestSpec {
        serde_json::from_value(serde_json::json!({
            "tenantId": tenant,
            "hostnames": [tenant],
        }))
        .expect("manifest")
    };
    create_test_upload_state_with(Some(vec![
        manifest("tenant-a.test"),
        manifest("tenant-b.test"),
    ]))
    .await
}

async fn create_test_upload_state_with(
    tenants: Option<Vec<crate::server::tenancy_bootstrap::TenantManifestSpec>>,
) -> (Arc<UploadState>, std::path::PathBuf) {
    let config = DatabaseConfig::default();
    let pool_config = PoolConfig;
    let db_pool = DatabasePool::try_new(config, pool_config).await.unwrap();

    // Run migrations
    let runner = MigrationRunner::global();
    runner.run(db_pool.global()).await.unwrap();

    // Create temp dir for local blob storage
    let upload_dir = std::env::temp_dir().join(format!("waddle-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&upload_dir).unwrap();

    let blob_storage: Arc<dyn crate::storage::BlobStorage> =
        Arc::new(crate::storage::LocalStorage::new(upload_dir.clone()));

    let db_pool = Arc::new(db_pool);
    let permission_actor = PermissionActor::spawn(PermissionActor::new_for_tests(Arc::new(
        db_pool.global().clone(),
    )));
    let muc_domain = jid::DomainPart::from_str("muc.example.com").expect("muc domain parses");
    let occupant_id_secret =
        OccupantIdSecret::try_new(b"test-occupant-id-secret-32-bytes-long".to_vec())
            .expect("test occupant-id secret meets length floor");
    let room_registry = RoomRegistryActor::spawn(RoomRegistryActor::new(
        muc_domain.to_string(),
        occupant_id_secret.clone(),
    ));
    let mut app_state = AppState::new_with_deps(AppStateDeps {
        db_pool: Arc::clone(&db_pool),
        blob_storage,
        inbox_storage: Arc::new(waddle_xmpp::inbox::storage::InMemoryInboxStorage::new()),
        spaces_metadata_store: Arc::new(crate::spaces_metadata::InMemorySpacesMetadataStore::new()),
        channel_space_link_store: Arc::new(
            crate::channel_space_links::InMemoryChannelSpaceLinkStore::new(),
        ),
        pubsub_storage: Arc::new(InMemoryPubSubStorage::new()),
        room_registry,
        spaces_jid: "spaces.example.com".parse().expect("spaces JID parses"),
        muc_domain,
        occupant_id_secret,
        permission_actor,
        server_owner_jids: Arc::from(Vec::<jid::BareJid>::new()),
        node_lifecycle: crate::node_lifecycle::NodeLifecycle::new(),
        max_websocket_connections: crate::config::MaxWebSocketConnections::default(),
        lineage_config: crate::config::LineageConfig::default(),
        server_hats: waddle_xmpp::xep::xep0317::ServerHats::default(),
    });
    if let Some(manifests) = tenants {
        let resolver = crate::server::tenant_routing::TenantHostResolver::multi_tenant(
            app_state.tenant_resolver.fallback_tenant(),
            &manifests,
        )
        .expect("tenant resolver");
        app_state.tenant_resolver = Arc::new(resolver);
        app_state.reconcile_tenant_runtimes();
    }
    let app_state = Arc::new(app_state);

    (Arc::new(UploadState::new(app_state)), upload_dir)
}

async fn create_test_slot(
    state: &UploadState,
    slot_id: &str,
    filename: &str,
    size: i64,
    content_type: &str,
) {
    create_test_slot_for(
        state,
        slot_id,
        "test@example.com",
        filename,
        size,
        content_type,
    )
    .await;
}

async fn create_test_slot_for(
    state: &UploadState,
    slot_id: &str,
    requester: &str,
    filename: &str,
    size: i64,
    content_type: &str,
) {
    let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(15)).to_rfc3339();
    let db = state.global_db();

    let query = r#"
        INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, status, expires_at)
        VALUES (?, ?, ?, ?, ?, 'pending', ?)
    "#;

    let conn = db.guard().await.unwrap();
    conn.execute(
        query,
        crate::db_params![slot_id, requester, filename, size, content_type, expires_at],
    )
    .await
    .unwrap();
}

async fn create_expired_slot(state: &UploadState, slot_id: &str) {
    // Create a slot that expired 1 hour ago
    let expires_at = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let db = state.global_db();

    let query = r#"
        INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, status, expires_at)
        VALUES (?, 'test@example.com', 'expired.txt', 100, 'text/plain', 'pending', ?)
    "#;

    let conn = db.guard().await.unwrap();
    conn.execute(query, crate::db_params![slot_id, expires_at])
        .await
        .unwrap();
}

#[tokio::test]
async fn link_preview_media_has_no_dedicated_http_route() {
    let (state, upload_dir) = create_test_upload_state().await;
    let app = router(state);

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/link-preview-media/sha256/86610c40efe63f0a46c58c4b605c164b4ffa3a3ad3f1dcf13e6ba4c59cb3ce16")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    std::fs::remove_dir_all(upload_dir).ok();
}

#[test]
fn upload_size_to_i64_rejects_values_outside_database_range() {
    assert_eq!(upload_size_to_i64(i64::MAX as u64), Some(i64::MAX));
    assert_eq!(upload_size_to_i64(i64::MAX as u64 + 1), None);
}

#[test]
fn max_upload_size_is_capped_to_database_range() {
    let configured = (i64::MAX as u64).saturating_add(1).to_string();
    assert_eq!(
        max_upload_size_from_env_value(Some(&configured)),
        MAX_DATABASE_UPLOAD_SIZE
    );
    assert_eq!(
        max_upload_size_from_env_value(Some("not-a-number")),
        DEFAULT_MAX_UPLOAD_SIZE
    );
}

#[tokio::test]
async fn test_upload_to_valid_slot() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();
    let file_content = b"Hello, World!";

    create_test_slot(
        &state,
        &slot_id,
        "test.txt",
        file_content.len() as i64,
        "text/plain",
    )
    .await;

    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", file_content.len().to_string())
                .body(Body::from(file_content.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    // Verify file was written
    let file_path = upload_dir
        .join("example.com")
        .join(&slot_id)
        .join("test.txt");
    assert!(file_path.exists());

    let saved_content = std::fs::read(&file_path).unwrap();
    assert_eq!(saved_content, file_content);

    // Verify slot status was updated
    let slot = get_upload_slot(state.global_actor(), &slot_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slot.status, "uploaded");
    assert!(slot.storage_key.is_some());

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_upload_options_cors_headers() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();
    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Origin", "https://compliance.conversations.im")
                .header("Access-Control-Request-Method", "PUT")
                .header("Access-Control-Request-Headers", "content-type")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "*"
    );
    assert!(response
        .headers()
        .contains_key("access-control-allow-methods"));
    assert!(response
        .headers()
        .contains_key("access-control-allow-headers"));

    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_upload_to_nonexistent_slot() {
    let (state, upload_dir) = create_test_upload_state().await;
    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/upload/nonexistent-slot")
                .header("Content-Type", "text/plain")
                .header("Content-Length", "5")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "slot_not_found");

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_upload_to_expired_slot() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();

    create_expired_slot(&state, &slot_id).await;

    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", "5")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::GONE);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "slot_expired");

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_upload_size_mismatch() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();

    // Create slot expecting 100 bytes
    create_test_slot(&state, &slot_id, "test.txt", 100, "text/plain").await;

    let app = router(state.clone());

    // Try to upload only 5 bytes
    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", "5")
                .body(Body::from("hello"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "size_mismatch");

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_upload_above_axum_default_limit_succeeds() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();
    let file_content = vec![b'a'; 4 * 1024 * 1024];

    create_test_slot(
        &state,
        &slot_id,
        "large.bin",
        file_content.len() as i64,
        "application/octet-stream",
    )
    .await;

    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "application/octet-stream")
                .header("Content-Length", file_content.len().to_string())
                .body(Body::from(file_content))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);

    let slot = get_upload_slot(state.global_actor(), &slot_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slot.status, "uploaded");

    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_download_uploaded_file() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();
    let file_content = b"Test file content";

    // Create and upload a file
    create_test_slot(
        &state,
        &slot_id,
        "download-test.txt",
        file_content.len() as i64,
        "text/plain",
    )
    .await;

    let app = router(state.clone());

    // Upload the file first
    let upload_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", file_content.len().to_string())
                .body(Body::from(file_content.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(upload_response.status(), StatusCode::CREATED);

    // Now download it
    let download_response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/files/{}/download-test.txt", slot_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(download_response.status(), StatusCode::OK);

    // Check headers
    let headers = download_response.headers();
    assert_eq!(
        headers.get("content-type").unwrap().to_str().unwrap(),
        "text/plain"
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .unwrap()
            .to_str()
            .unwrap(),
        "nosniff"
    );
    assert!(headers
        .get("content-security-policy")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("sandbox"));

    // Check content
    let body = download_response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(body.as_ref(), file_content);

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_download_nonexistent_file() {
    let (state, upload_dir) = create_test_upload_state().await;
    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/files/nonexistent/file.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_download_pending_slot() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();

    // Create a slot but don't upload to it
    create_test_slot(&state, &slot_id, "pending.txt", 100, "text/plain").await;

    let app = router(state.clone());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/files/{}/pending.txt", slot_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "file_not_found");
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("not yet uploaded"));

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

#[tokio::test]
async fn test_double_upload_fails() {
    let (state, upload_dir) = create_test_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();
    let file_content = b"Hello, World!";

    create_test_slot(
        &state,
        &slot_id,
        "test.txt",
        file_content.len() as i64,
        "text/plain",
    )
    .await;

    let app = router(state.clone());

    // First upload should succeed
    let response1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", file_content.len().to_string())
                .body(Body::from(file_content.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response1.status(), StatusCode::CREATED);

    // Second upload should fail
    let response2 = app
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", file_content.len().to_string())
                .body(Body::from(file_content.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response2.status(), StatusCode::CONFLICT);

    let body = response2.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "slot_already_used");

    // Cleanup
    std::fs::remove_dir_all(&upload_dir).ok();
}

// === Tenant isolation ===

/// The upload router behind the strict `Host` tenant middleware, as served.
fn tenant_app(state: &Arc<UploadState>) -> axum::Router {
    router(state.clone()).layer(axum::middleware::from_fn_with_state(
        state.app_state.tenant_resolver.clone(),
        crate::server::tenant_routing::resolve_tenant_host,
    ))
}

fn put_request(host: &str, slot_id: &str, body: &'static [u8]) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(format!("/api/upload/{slot_id}"))
        .header("Host", host)
        .header("Content-Length", body.len().to_string())
        .body(Body::from(body))
        .unwrap()
}

fn get_request(host: &str, slot_id: &str, filename: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(format!("/api/files/{slot_id}/{filename}"))
        .header("Host", host)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn tenant_cannot_fetch_or_overwrite_another_tenants_object() {
    let (state, upload_dir) = create_two_tenant_upload_state().await;
    let app = tenant_app(&state);
    let slot_id = uuid::Uuid::new_v4().to_string();
    create_test_slot_for(
        &state,
        &slot_id,
        "alice@tenant-a.test",
        "secret.txt",
        6,
        "text/plain",
    )
    .await;

    // Tenant B's host cannot PUT into tenant A's pending slot.
    let response = app
        .clone()
        .oneshot(put_request("tenant-b.test", &slot_id, b"hijack"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let slot = get_upload_slot(state.global_actor(), &slot_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slot.status, "pending");

    // Tenant A uploads it; the object lives under tenant A's key prefix.
    let response = app
        .clone()
        .oneshot(put_request("tenant-a.test", &slot_id, b"secret"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(upload_dir
        .join("tenant-a.test")
        .join(&slot_id)
        .join("secret.txt")
        .exists());

    // Tenant B can neither overwrite it nor fetch it.
    let response = app
        .clone()
        .oneshot(put_request("tenant-b.test", &slot_id, b"hijack"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(get_request("tenant-b.test", &slot_id, "secret.txt"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // The owning tenant still can.
    let response = app
        .oneshot(get_request("tenant-a.test", &slot_id, "secret.txt"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), b"secret");

    std::fs::remove_dir_all(upload_dir).ok();
}

#[tokio::test]
async fn multi_tenant_request_without_resolved_tenant_is_refused() {
    let (state, upload_dir) = create_two_tenant_upload_state().await;
    // The bare router has no tenant middleware: no tenant is resolved.
    let app = router(state.clone());
    let slot_id = uuid::Uuid::new_v4().to_string();
    create_test_slot_for(
        &state,
        &slot_id,
        "alice@tenant-a.test",
        "secret.txt",
        6,
        "text/plain",
    )
    .await;

    let response = app
        .clone()
        .oneshot(put_request("tenant-a.test", &slot_id, b"secret"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    let slot = get_upload_slot(state.global_actor(), &slot_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slot.status, "pending");

    // Even an object that exists is not served to an unresolved request.
    let response = tenant_app(&state)
        .oneshot(put_request("tenant-a.test", &slot_id, b"secret"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = app
        .oneshot(get_request("tenant-a.test", &slot_id, "secret.txt"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);

    std::fs::remove_dir_all(upload_dir).ok();
}

#[tokio::test]
async fn unknown_host_is_refused_before_any_slot_lookup() {
    let (state, upload_dir) = create_two_tenant_upload_state().await;
    let slot_id = uuid::Uuid::new_v4().to_string();
    create_test_slot_for(
        &state,
        &slot_id,
        "alice@tenant-a.test",
        "secret.txt",
        6,
        "text/plain",
    )
    .await;
    let response = tenant_app(&state)
        .oneshot(put_request("evil.test", &slot_id, b"secret"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    std::fs::remove_dir_all(upload_dir).ok();
}

/// A tenant with its own services keeps its upload slots in its own
/// database: the slot is read and marked uploaded there, not in the
/// deployment's shared one.
#[tokio::test]
async fn upload_slot_is_served_from_the_tenants_own_database() {
    use crate::server::tenant_services::TenantServicesFactory;

    let (state, upload_dir) = create_test_upload_state().await;
    let tenant_dir = tempfile::tempdir().unwrap();
    let tenant_id = state.app_state.tenant_resolver.fallback_tenant().tenant_id;
    state
        .app_state
        .open_tenant_services(&TenantServicesFactory::new(tenant_dir.path()), &tenant_id)
        .await
        .unwrap();
    let runtime = state.app_state.tenant_runtime(&tenant_id).unwrap();
    assert!(runtime.has_own_services());

    let slot_id = uuid::Uuid::new_v4().to_string();
    let file_content = b"Hello, own database!";
    let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(15)).to_rfc3339();
    runtime
        .db
        .global()
        .guard()
        .await
        .unwrap()
        .execute(
            "INSERT INTO upload_slots (id, requester_jid, filename, size_bytes, content_type, status, expires_at) \
             VALUES (?, 'test@example.com', 'own.txt', ?, 'text/plain', 'pending', ?)",
            crate::db_params![slot_id.as_str(), file_content.len() as i64, expires_at],
        )
        .await
        .unwrap();
    // The deployment's database has no such slot.
    assert!(get_upload_slot(state.global_actor(), &slot_id)
        .await
        .unwrap()
        .is_none());

    let response = router(state.clone())
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!("/api/upload/{}", slot_id))
                .header("Content-Type", "text/plain")
                .header("Content-Length", file_content.len().to_string())
                .body(Body::from(file_content.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let slot = get_upload_slot(runtime.db.global_actor().clone(), &slot_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(slot.status, "uploaded");
    assert!(get_upload_slot(state.global_actor(), &slot_id)
        .await
        .unwrap()
        .is_none());

    let download = router(state.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/api/files/{}/own.txt", slot_id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);

    std::fs::remove_dir_all(&upload_dir).ok();
}

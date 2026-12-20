//! The production startup path on per-tenant Turso storage (ADR-0022): the
//! server boots from `WADDLE_STORAGE=tenant-turso`, the default tenant and
//! every other manifest tenant write to files of their own, and a missing or
//! different storage mode is a startup error that says what to set.
#![cfg(feature = "test-support")]

use std::time::Duration;

use waddle_tenancy::{tenant_params, TenantDb, TenantDbOptions};
use waddle_ws_test_support::{TestServer, WsXmppClient};

/// Write the manifests of the default tenant (`localhost`) and a second
/// tenant into a fresh tenants directory.
pub(crate) fn write_manifests(dir: &std::path::Path) {
    for (tenant, host) in [("localhost", "localhost"), ("second.test", "second.test")] {
        std::fs::write(
            dir.join(format!("{tenant}.json")),
            format!(
                r#"{{"tenantId":"{tenant}","admins":["admin@{tenant}"],"hostnames":["{host}"]}}"#
            ),
        )
        .expect("write manifest");
    }
}

async fn count(path: &std::path::Path, table: &str) -> i64 {
    count_where(path, table, "1 = 1").await
}

async fn count_where(path: &std::path::Path, table: &str, condition: &str) -> i64 {
    let db = TenantDb::open(path, TenantDbOptions::default())
        .await
        .expect("open tenant database");
    let rows = db
        .query(
            format!("SELECT count(*) FROM {table} WHERE {condition}"),
            tenant_params![],
        )
        .await
        .expect("count");
    let n = rows[0].i64(0).expect("integer");
    db.close().await.expect("close");
    n
}

#[tokio::test]
async fn two_tenants_write_to_different_files() {
    let data = tempfile::tempdir().expect("data dir");
    let tenants = tempfile::tempdir().expect("tenants dir");
    write_manifests(tenants.path());
    let data_dir = data.path().to_string_lossy().into_owned();
    let tenants_dir = tenants.path().to_string_lossy().into_owned();

    let server = TestServer::start_with_extra_envs(
        &[],
        &[
            ("WADDLE_TURSO_DATA_DIR", data_dir.as_str()),
            ("WADDLE_TENANTS_DIR", tenants_dir.as_str()),
        ],
    );
    // The default tenant's account is provisioned into its own file; a
    // login proves the server serves from it.
    let mut client = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        "localhost",
        "admin",
        server.fixed_account_password(),
        "desk",
    )
    .await
    .expect("the default tenant's account signs in");
    drop(client.recv_timeout(Duration::from_millis(200)).await);
    drop(client);
    drop(server);

    let default_file = data.path().join("localhost.db");
    let second_file = data.path().join("second.test.db");
    assert!(
        data.path().join("template.db").exists(),
        "baseline template"
    );
    assert!(default_file.exists(), "default tenant file");
    assert!(second_file.exists(), "second tenant file");
    assert_ne!(default_file, second_file);
    assert!(
        count(&default_file, "native_users").await >= 1,
        "the default tenant's account is in its file"
    );
    assert_eq!(
        count(&second_file, "native_users").await,
        0,
        "the second tenant's file holds none of the default tenant's accounts"
    );
    // Each tenant's declared rooms are seeded in its own file only.
    for (file, seeded, other) in [
        (&default_file, "localhost", "second.test"),
        (&second_file, "second.test", "localhost"),
    ] {
        let chat_of = |tenant: &str| format!("id = 'chat' AND tenant_id = '{tenant}'");
        assert_eq!(
            count_where(file, "channels", &chat_of(seeded)).await,
            1,
            "the rooms of {seeded} are in its file"
        );
        assert_eq!(
            count_where(file, "channels", &chat_of(other)).await,
            0,
            "no room of {other} is in the file of {seeded}"
        );
    }
    // Both files were attested at startup (enrolled under the deployment).
    for file in [&default_file, &second_file] {
        assert_eq!(count(file, "_lineage").await, 1, "{}", file.display());
    }
}

/// Run the server binary with no `WADDLE_*` environment but `envs`; its exit
/// status and stderr.
fn run_server(envs: &[(&str, &str)]) -> (bool, String) {
    let mut command = std::process::Command::new(waddle_ws_test_support::waddle_server_binary());
    for (key, _) in std::env::vars() {
        if key.starts_with("WADDLE_") || key.starts_with("OTEL_") {
            command.env_remove(key);
        }
    }
    command.env(
        "WADDLE_SESSION_KEY",
        "integration-test-session-key-32-bytes-long",
    );
    command.env(
        "WADDLE_OCCUPANT_ID_SECRET",
        "integration-test-occupant-id-secret-32-bytes-long",
    );
    command.env("WADDLE_HTTP_ADDR", "127.0.0.1:0");
    command.env("WADDLE_CERTS_EPHEMERAL", "true");
    for (key, value) in envs {
        command.env(key, value);
    }
    let output = command.output().expect("run waddle-server");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned()
            + &String::from_utf8_lossy(&output.stdout),
    )
}

#[test]
fn startup_without_the_storage_mode_says_what_to_set() {
    let (ok, output) = run_server(&[]);
    assert!(!ok);
    assert!(
        output.contains("WADDLE_STORAGE is not set")
            && output.contains("WADDLE_STORAGE=tenant-turso"),
        "{output}"
    );
}

#[test]
fn startup_with_another_storage_mode_is_refused() {
    let (ok, output) = run_server(&[("WADDLE_STORAGE", "sqlite")]);
    assert!(!ok);
    assert!(
        output.contains("WADDLE_STORAGE='sqlite' is not supported"),
        "{output}"
    );
}

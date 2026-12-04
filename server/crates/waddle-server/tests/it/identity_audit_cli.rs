use std::ffi::OsString;
use std::path::Path;
use std::process::Output;

use serde_json::Value;
use tempfile::TempDir;
use tokio::process::Command;

/// Open the SQLite file at `path` (creating it if absent) and keep it open.
async fn open_fixture(path: &Path) -> (turso::Database, turso::Connection) {
    let database = turso::Builder::new_local(path.to_str().expect("utf-8 path"))
        .build()
        .await
        .expect("fixture database");
    let connection = database.connect().expect("fixture connection");
    (database, connection)
}

/// Run `statements` against the file, then close it so the audit can open it.
async fn execute(path: &Path, statements: &[&str]) {
    let (_database, connection) = open_fixture(path).await;
    for statement in statements {
        connection
            .execute(statement, ())
            .await
            .expect("fixture statement");
    }
}

async fn fixture() -> (TempDir, String) {
    let directory = tempfile::tempdir().expect("fixture directory");
    let path = directory.path().join("accounts.sqlite");
    execute(
        &path,
        &[
            "CREATE TABLE users(jid TEXT PRIMARY KEY, xmpp_localpart TEXT, localpart_key TEXT)",
            "CREATE TABLE native_users(id INTEGER PRIMARY KEY, username TEXT, domain TEXT, jid_key TEXT)",
        ],
    )
    .await;
    (directory, format!("sqlite://{}", path.display()))
}

fn audit_executable() -> OsString {
    // Runtime paths are remapped when nextest extracts an archive. Cargo 1.94+
    // also supplies its binary path at runtime for ordinary cargo test runs.
    std::env::var_os("NEXTEST_BIN_EXE_waddle_identity_audit")
        .or_else(|| std::env::var_os("CARGO_BIN_EXE_waddle-identity-audit"))
        .expect("test runner must provide the runtime identity-audit executable path")
}

fn audit_command(url: &str, report: &Path, extra: &[&str]) -> Command {
    let mut command = Command::new(audit_executable());
    command
        .kill_on_drop(true)
        .env("WADDLE_IDENTITY_AUDIT_DATABASE_URL", url)
        .args([
            "--driver",
            "sqlite",
            "--oidc-home-domain",
            "home.example.test",
            "--report",
        ])
        .arg(report)
        .args(extra);
    command
}

async fn audit(url: &str, report: &Path, extra: &[&str]) -> Output {
    audit_command(url, report, extra)
        .output()
        .await
        .expect("run audit executable")
}

fn public_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[tokio::test]
async fn complete_findings_keep_identifiers_in_private_artifact_only() {
    let (directory, url) = fixture().await;
    execute(
        &directory.path().join("accounts.sqlite"),
        &[
            "INSERT INTO users VALUES('private-alice@home.example.test','private-alice','private-alice')",
            "INSERT INTO native_users VALUES(1,'private-alice','home.example.test','private-alice@home.example.test')",
        ],
    )
    .await;
    let corpus = directory.path().join("frames.json");
    std::fs::write(
        &corpus,
        r#"["<message xmlns='jabber:client' to='fu&#xDF;ball@home.example.test'/>"]"#,
    )
    .expect("corpus");
    let report = directory.path().join("report.json");
    let output = audit(&url, &report, &["--frames", corpus.to_str().expect("path")]).await;
    assert_eq!(output.status.code(), Some(1), "{}", public_output(&output));
    let public = public_output(&output);
    for private in [
        "private-alice",
        "home.example.test",
        "fußball",
        "fussball",
        &url,
    ] {
        assert!(
            !public.contains(private),
            "identifier leaked to public output"
        );
    }
    let artifact: Value =
        serde_json::from_slice(&std::fs::read(&report).expect("private report")).expect("JSON");
    assert_eq!(artifact["status"], "complete_with_findings");
    assert_eq!(artifact["users_snapshot_complete"], true);
    assert_eq!(artifact["native_users_snapshot_complete"], true);
    assert_eq!(artifact["accounts"].as_array().expect("accounts").len(), 2);
    assert_eq!(
        artifact["collisions"].as_array().expect("collisions").len(),
        3
    );
    assert_eq!(
        artifact["frames"][0]["to"]["original_xml_decoded"],
        "fußball@home.example.test"
    );
    assert_eq!(
        artifact["frames"][0]["to"]["current_parser_jid"],
        "fussball@home.example.test"
    );
}

#[tokio::test]
async fn complete_empty_inventory_reports_two_present_sources() {
    let (directory, url) = fixture().await;
    let report = directory.path().join("report.json");
    let output = audit(&url, &report, &[]).await;
    assert_eq!(output.status.code(), Some(0), "{}", public_output(&output));
    let artifact: Value =
        serde_json::from_slice(&std::fs::read(report).expect("report")).expect("JSON");
    assert_eq!(artifact["status"], "complete_no_findings");
    assert_eq!(artifact["accounts"], serde_json::json!([]));
    assert_eq!(artifact["frame_corpus_requested"], false);
    assert_eq!(
        artifact["limitations"]
            .as_array()
            .expect("limitations")
            .len(),
        5
    );
}

#[tokio::test]
async fn incomplete_source_or_frame_corpus_never_publishes_a_report() {
    for failure in ["schema", "limit", "frames"] {
        let (directory, url) = fixture().await;
        let path = directory.path().join("accounts.sqlite");
        if failure == "schema" {
            execute(&path, &["DROP TABLE native_users"]).await;
        } else {
            execute(&path, &["INSERT INTO users VALUES('private@home.example.test','private','private'),('other@home.example.test','other','other')"]).await;
        }
        let report = directory.path().join("report.json");
        let output = match failure {
            "limit" => audit(&url, &report, &["--max-rows", "1"]).await,
            "frames" => {
                audit(
                    &url,
                    &report,
                    &["--frames", "/nonexistent-private-frame-corpus"],
                )
                .await
            }
            _ => audit(&url, &report, &[]).await,
        };
        assert_eq!(output.status.code(), Some(2), "{}", public_output(&output));
        assert!(public_output(&output).contains("incomplete"));
        assert!(!public_output(&output).contains("private"));
        assert!(!report.exists());
    }
}

#[tokio::test]
async fn a_database_another_process_holds_open_is_incomplete_without_a_report() {
    let (directory, url) = fixture().await;
    // The tenant engine takes an exclusive lock on the file, so the audit
    // cannot read a database that is still open elsewhere.
    let holder = open_fixture(&directory.path().join("accounts.sqlite")).await;
    let report = directory.path().join("report.json");
    let output = audit(&url, &report, &["--timeout-seconds", "1"]).await;
    drop(holder);
    assert_eq!(output.status.code(), Some(2), "{}", public_output(&output));
    assert!(public_output(&output).contains("incomplete"));
    assert!(!report.exists());
}

#[tokio::test]
async fn connection_and_argument_failures_do_not_echo_sensitive_values() {
    let directory = tempfile::tempdir().expect("directory");
    let report = directory.path().join("report.json");
    for extra in [&[][..], &["--max-rows", "private-account@example.test"][..]] {
        let output = audit(
            "sqlite://private-secret@example.test/absent",
            &report,
            extra,
        )
        .await;
        assert_eq!(output.status.code(), Some(2));
        let public = public_output(&output);
        assert!(!public.contains("private-"));
        assert!(!public.contains("example.test"));
        assert!(!report.exists());
    }
}

#[tokio::test]
async fn encoded_file_uri_cannot_hide_accounts_behind_a_decoy() {
    let (directory, url) = fixture().await;
    execute(
        &directory.path().join("accounts.sqlite"),
        &[
            "INSERT INTO users VALUES('wal-private@home.example.test','wal-private','wal-private')",
            "INSERT INTO native_users VALUES(1,'wal-private','home.example.test','wal-private@home.example.test')",
        ],
    )
    .await;

    let report = directory.path().join("normal.json");
    let normal = audit(&url, &report, &[]).await;
    assert_eq!(normal.status.code(), Some(1), "{}", public_output(&normal));
    let artifact: Value =
        serde_json::from_slice(&std::fs::read(report).expect("normal report")).expect("JSON");
    assert_eq!(artifact["accounts"].as_array().expect("accounts").len(), 2);
    assert_eq!(
        artifact["collisions"].as_array().expect("collisions").len(),
        3
    );

    std::fs::write(
        directory.path().join("file:accounts.sqlite?immutable=true"),
        [],
    )
    .expect("literal decoy inspected by previous URL parser");
    for (index, malicious) in [
        "sqlite://file:accounts.sqlite%3Fimmutable=true".to_owned(),
        "sqlite://%66ile:accounts.sqlite%3fimmutable=true".to_owned(),
        "sqlite://file:accounts.sqlite%253Fimmutable=true".to_owned(),
        format!("{url}%3Fimmutable=true"),
        format!("{url}?immutable=true"),
    ]
    .into_iter()
    .enumerate()
    {
        let report = directory.path().join(format!("rejected-{index}.json"));
        let output = audit_command(&malicious, &report, &[])
            .current_dir(directory.path())
            .output()
            .await
            .expect("audit encoded URI");
        assert_eq!(output.status.code(), Some(2), "{}", public_output(&output));
        assert!(!report.exists());
        assert!(!public_output(&output).contains("wal-private"));
    }
}

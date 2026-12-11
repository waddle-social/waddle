//! WebSocket XMPP test client and test server harness.
//!
//! - `TestServer` spawns the `waddle-server` binary with test env vars and
//!   waits for it to become ready.
//! - `WsXmppClient` connects via WebSocket and authenticates with SCRAM-SHA-256.
//! - [`iq`] sends typed IQs over a connected client and [`stanza`] builds the
//!   requests and reply checks suites share.
//!
//! This lives in its own crate (rather than a `tests/ws_common/mod.rs`
//! shared module) so that every integration-test binary links the same
//! compiled library: helpers unused by one particular test binary are
//! still reachable public API of this crate, so per-binary `dead_code`
//! warnings cannot fire and no lint suppressions are needed.

pub mod iq;
pub mod sql;
pub mod stanza;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
use quick_xml::events::Event;
use quick_xml::Reader;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite};

/// Re-exported so suites can match on raw frames from
/// [`WsXmppClient::recv_raw_timeout`] without a direct dependency.
pub use tokio_tungstenite::tungstenite as raw_ws;

type HmacSha256 = Hmac<Sha256>;

const RECV_TIMEOUT: Duration = Duration::from_secs(10);
pub const TEST_GIT_SHA: &str = "feedface1234567890abcdef";
// Each test spawns a fresh waddle-server binary; startup includes
// ephemeral cert generation (CPU-bound ring keygen) before listeners
// bind. Under `cargo test --test-threads=N` several servers race for
// CPU and one can miss a tight budget on slower CI runners. Use a longer
// budget to reduce CI flake during full-workspace test runs.
const SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

/// The filesystem path of a `sqlite://<path>?mode=rwc` URL.
fn sqlite_url_path(url: &str) -> std::path::PathBuf {
    let path = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .unwrap_or(url);
    std::path::PathBuf::from(path.split('?').next().unwrap_or(path))
}

/// Locate the `waddle-server` binary produced by the current build.
///
/// Test runners publish the binary's location at run time in
/// `CARGO_BIN_EXE_waddle-server`: cargo for its own test targets, and
/// nextest for every test, with the path rewritten when an archive is
/// extracted somewhere other than where it was built. The compile-time
/// `env!` form of that variable names the build directory, which does not
/// exist on an archive's runner, so callers spawn this path instead.
///
/// Without that variable (a test-support target cargo did not give it to),
/// the binary is found next to the test's `deps/` directory: integration
/// test executables run from `<target>/<profile>/deps/`, and cargo places
/// package binaries one directory up. Running the tests through cargo
/// (`cargo test -p waddle-server`, `cargo test --workspace`) always builds
/// the binary before the tests execute.
pub fn waddle_server_binary() -> std::path::PathBuf {
    if let Some(bin) = std::env::var_os("CARGO_BIN_EXE_waddle-server") {
        return bin.into();
    }
    let exe = std::env::current_exe().expect("current test executable path");
    let profile_dir = exe
        .parent() // <target>/<profile>/deps
        .and_then(std::path::Path::parent) // <target>/<profile>
        .expect("test executable directory layout");
    let bin = profile_dir.join(format!("waddle-server{}", std::env::consts::EXE_SUFFIX));
    assert!(
        bin.exists(),
        "waddle-server binary not found at {}; run the tests via cargo \
         (e.g. `cargo test -p waddle-server`) so the binary is built first",
        bin.display()
    );
    bin
}

/// Suspend a child process the calling test spawned and still owns, so the
/// child cannot observe a reply that has already reached its socket.
///
/// Sent via the raw syscall: the Nix test sandbox and NixOS hosts provide no
/// `/bin/kill`, and an external binary would be a `PATH` dependency.
pub fn suspend_child_process(pid: u32) {
    let pid = libc::pid_t::try_from(pid).expect("child PID fits pid_t");
    // SAFETY: the caller holds the unreaped child handle this PID came from,
    // so the signal cannot reach a recycled PID.
    let rc = unsafe { libc::kill(pid, libc::SIGSTOP) };
    assert_eq!(rc, 0, "kill(SIGSTOP) failed for pid {pid}");
}

// ---------------------------------------------------------------------------
// Test server harness
// ---------------------------------------------------------------------------

/// A running waddle-server process for integration tests.
///
/// Spawns the binary with ephemeral certs and the fixed test account enabled.
/// The server binds HTTP to port 0 and writes the actual port to a temp file
/// so there are no TOCTOU port conflicts between parallel tests.
/// Kills the process on drop.
pub struct TestServer {
    process: Child,
    http_port: u16,
    port_file: std::path::PathBuf,
    upload_dir: std::path::PathBuf,
    /// Removed on drop when it belongs to this process alone.
    temp_data_dir: Option<std::path::PathBuf>,
    seam_dir: Option<std::path::PathBuf>,
    fixed_account_password: String,
    test_profile_publish_token: String,
    test_sql_token: String,
}

/// File-backed rendezvous for one server process's failed-resume lifecycle
/// characterization. The unique directory is owned and removed by its
/// `TestServer`, so parallel tests cannot share control state.
pub struct FailedResumeSeam {
    arm_file: std::path::PathBuf,
    continue_file: std::path::PathBuf,
    cleanup_release_file: std::path::PathBuf,
    events_file: std::path::PathBuf,
}

impl TestServer {
    /// Start a waddle-server with test configuration on dynamic ports.
    pub fn start() -> Self {
        Self::start_with_extra_accounts(&[])
    }

    /// Start a waddle-server and seed additional native users.
    pub fn start_with_extra_accounts(extra_accounts: &[(&str, &str)]) -> Self {
        Self::spawn(extra_accounts, None, None, &[])
    }

    /// Start a waddle-server pointed at a persistent SQLite file. Used by tests
    /// that need state to survive a server restart (e.g. XEP-0237 T5).
    /// `database_url` is passed verbatim as `WADDLE_DATABASE_URL`, e.g.
    /// `format!("sqlite://{}?mode=rwc", path.display())`.
    pub fn start_persistent_with_extra_accounts(
        database_url: &str,
        extra_accounts: &[(&str, &str)],
    ) -> Self {
        Self::spawn(extra_accounts, Some(database_url.to_string()), None, &[])
    }

    /// Start a waddle-server pointed at a persistent SQLite MAM database,
    /// while leaving the user/inbox/pubsub stores in-memory. Used by tests
    /// that need to exercise the production-shaped MAM read/write path
    /// against a real on-disk SQLite backend (rather than the
    /// `sqlite::memory:` shortcut the rest of the harness uses).
    pub fn start_with_persistent_mam(mam_database_url: &str) -> Self {
        // MAM is colocated with the global database (ingress authority), so a
        // persistent MAM archive means a persistent global database.
        Self::spawn(
            &[],
            Some(mam_database_url.to_string()),
            Some(mam_database_url.to_string()),
            &[],
        )
    }

    /// Start a waddle-server with additional environment variables
    /// merged into the spawn. The harness strips parent `WADDLE_*`
    /// envs to make tests deterministic; this hook is the only path
    /// for tests that need a specific `WADDLE_*` or feature-toggling
    /// env present (e.g. `LIVEKIT_*` for A/V call tests).
    pub fn start_with_extra_envs(
        extra_accounts: &[(&str, &str)],
        extra_envs: &[(&str, &str)],
    ) -> Self {
        Self::spawn(extra_accounts, None, None, extra_envs)
    }

    /// Start a server with the opt-in failed-resume lifecycle seam scoped to
    /// this process and the supplied exact account/resource.
    pub fn start_with_failed_resume_seam(
        extra_accounts: &[(&str, &str)],
        bare_jid: &str,
        full_jid: &str,
    ) -> (Self, FailedResumeSeam) {
        let directory = std::env::temp_dir().join(format!(
            "waddle-failed-resume-seam-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).expect("create failed-resume seam directory");
        let seam = FailedResumeSeam {
            arm_file: directory.join("arm-stream"),
            continue_file: directory.join("continue-finalization"),
            cleanup_release_file: directory.join("release-cleanup"),
            events_file: directory.join("events"),
        };
        let arm_file = seam.arm_file.to_string_lossy().into_owned();
        let continue_file = seam.continue_file.to_string_lossy().into_owned();
        let cleanup_release_file = seam.cleanup_release_file.to_string_lossy().into_owned();
        let events_file = seam.events_file.to_string_lossy().into_owned();
        let envs = [
            ("WADDLE_TEST_SEAM_FAILED_RESUME_ACCOUNT", bare_jid),
            ("WADDLE_TEST_SEAM_FAILED_RESUME_JID", full_jid),
            ("WADDLE_TEST_SEAM_FAILED_RESUME_ARM_FILE", arm_file.as_str()),
            (
                "WADDLE_TEST_SEAM_FAILED_RESUME_CONTINUE_FILE",
                continue_file.as_str(),
            ),
            (
                "WADDLE_TEST_SEAM_FAILED_RESUME_CLEANUP_RELEASE_FILE",
                cleanup_release_file.as_str(),
            ),
            (
                "WADDLE_TEST_SEAM_FAILED_RESUME_EVENTS_FILE",
                events_file.as_str(),
            ),
        ];
        let mut server = Self::spawn(extra_accounts, None, None, &envs);
        server.seam_dir = Some(directory);
        (server, seam)
    }

    /// Combine persistent SQLite with extra `WADDLE_*` env vars. Used
    /// by tests that need to point the harness at a fixed sqlite file
    /// AND tune janitor intervals (e.g. `WADDLE_NOTIFICATION_OUTBOX_JANITOR_INTERVAL`).
    pub fn start_persistent_with_extra_envs(
        database_url: &str,
        extra_accounts: &[(&str, &str)],
        extra_envs: &[(&str, &str)],
    ) -> Self {
        Self::spawn(
            extra_accounts,
            Some(database_url.to_string()),
            None,
            extra_envs,
        )
    }

    fn spawn(
        extra_accounts: &[(&str, &str)],
        database_url: Option<String>,
        mam_database_url: Option<String>,
        extra_envs: &[(&str, &str)],
    ) -> Self {
        let bin = waddle_server_binary();
        let fixed_account_password = format!("ws-test-password-{}", uuid::Uuid::new_v4());
        let test_profile_publish_token = uuid::Uuid::new_v4().to_string();
        let test_sql_token = uuid::Uuid::new_v4().to_string();
        let extra_accounts_env = extra_accounts
            .iter()
            .map(|(username, password)| format!("{username}:{password}"))
            .collect::<Vec<_>>()
            .join(",");
        // Storage is per-tenant Turso (ADR-0022): every tenant's database is
        // a file under one data directory, so every start enrolls it under
        // one fixed deployment UUID and restart-persistence tests re-verify
        // the same identity across server generations. A caller-supplied
        // SQLite file (global OR MAM) names a persistent server: its data
        // directory sits next to that path and survives restarts. Otherwise
        // the directory is unique to this process.
        let persistent_path = database_url
            .as_deref()
            .or(mam_database_url.as_deref())
            .map(sqlite_url_path);
        let temp_data_dir = persistent_path.is_none().then(|| {
            std::env::temp_dir().join(format!("waddle-test-tenants-{}", uuid::Uuid::new_v4()))
        });
        let data_dir = match persistent_path {
            Some(path) => {
                let mut dir = path.into_os_string();
                dir.push(".tenants");
                std::path::PathBuf::from(dir)
            }
            None => temp_data_dir.clone().unwrap_or_default(),
        };

        // Temp file where the server writes its bound HTTP port
        let port_file =
            std::env::temp_dir().join(format!("waddle-test-port-{}", uuid::Uuid::new_v4()));
        let upload_dir =
            std::env::temp_dir().join(format!("waddle-test-uploads-{}", uuid::Uuid::new_v4()));

        let mut command = Command::new(&bin);
        for (key, _) in std::env::vars() {
            // A developer's own LiveKit settings would give every test
            // server a shared SFU; a test that wants one passes it.
            if key.starts_with("WADDLE_") || key.starts_with("OTEL_") || key.starts_with("LIVEKIT_")
            {
                command.env_remove(key);
            }
        }
        command
            .env("WADDLE_CERTS_EPHEMERAL", "true")
            .env("WADDLE_TEST_FIXED_ACCOUNT_ENABLED", "true")
            .env(
                "WADDLE_TEST_FIXED_ACCOUNT_PASSWORD",
                &fixed_account_password,
            )
            .env("WADDLE_TEST_EXTRA_FIXED_ACCOUNTS", extra_accounts_env)
            .env(
                "WADDLE_TEST_PROFILE_PUBLISH_TOKEN",
                &test_profile_publish_token,
            )
            // The fixed test account ("admin") is always provisioned as a
            // tenant admin so integration tests can exercise owner-gated
            // operations (MUC creation, Space node creation, etc.)
            .env("WADDLE_TEST_SQL_TOKEN", &test_sql_token)
            .env("WADDLE_SERVER_ADMINS", "admin@localhost")
            .env("WADDLE_HTTP_ADDR", "127.0.0.1:0")
            .env("WADDLE_XMPP_DOMAIN", "localhost")
            .env("WADDLE_STORAGE", "tenant-turso")
            .env("WADDLE_TURSO_DATA_DIR", &data_dir)
            .env(
                "WADDLE_DEPLOYMENT_UUID",
                "018f47b2-4b2e-7a3a-9a4c-52a5a6a97e57",
            )
            .env("WADDLE_DB_LINEAGE_ACTION", "enroll");
        command
            // MAM, inbox, SM, and pending delivery share the global database (the server
            // falls back to WADDLE_DATABASE_URL when these are unset).
            .env("WADDLE_UPLOAD_DIR", &upload_dir)
            .env("WADDLE_GIT_SHA", TEST_GIT_SHA)
            .env(
                "WADDLE_SESSION_KEY",
                "integration-test-session-key-32-bytes-long",
            )
            .env(
                "WADDLE_OCCUPANT_ID_SECRET",
                "integration-test-occupant-id-secret-32-bytes-long",
            )
            .env("WADDLE_HTTP_PORT_FILE", &port_file);
        command.env("WADDLE_XMPP_PUBSUB_DATABASE_URL", "sqlite::memory:");
        // A startup failure is reported from the tail of the server's stderr.
        // An inherited RUST_BACKTRACE (CI sets it) would fill that tail with
        // frames and push the error message out of it.
        command.env("RUST_BACKTRACE", "0");
        for (key, value) in extra_envs {
            command.env(*key, *value);
        }
        // The server's stderr goes to a file, so a server that exits before
        // it is ready can say why in the test's panic. The file is removed
        // once the server is listening.
        let stderr_file =
            std::env::temp_dir().join(format!("waddle-test-stderr-{}", uuid::Uuid::new_v4()));
        if std::env::var("WADDLE_TEST_SERVER_STDIO").as_deref() == Ok("inherit") {
            command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        } else {
            let stderr =
                std::fs::File::create(&stderr_file).map_or_else(|_| Stdio::null(), Stdio::from);
            command.stdout(Stdio::null()).stderr(stderr);
        }
        let mut child = command
            .spawn()
            .unwrap_or_else(|e| panic!("Failed to start waddle-server at {}: {e}", bin.display()));

        // Poll the port file until the server writes it
        let deadline = Instant::now() + SERVER_STARTUP_TIMEOUT;
        let http_port = loop {
            if let Some(status) = child.try_wait().expect("poll server startup status") {
                let stderr = std::fs::read_to_string(&stderr_file).unwrap_or_default();
                let _ = std::fs::remove_file(&stderr_file);
                let report = startup_error_report(&stderr);
                if report.is_empty() {
                    // Inherited stdio already printed the error above.
                    panic!("Server exited before writing its port file: {status}");
                }
                panic!(
                    "Server exited before writing its port file: {status}; \
                     its stderr:\n{report}"
                );
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("Server failed to write port file within {SERVER_STARTUP_TIMEOUT:?}");
            }
            if let Ok(contents) = std::fs::read_to_string(&port_file) {
                if let Ok(port) = contents.trim().parse::<u16>() {
                    // The server keeps its open handle; only the name goes.
                    let _ = std::fs::remove_file(&stderr_file);
                    break port;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        // Wait for the port to actually accept connections
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut listening = false;
        while Instant::now() < deadline {
            if TcpStream::connect(format!("127.0.0.1:{http_port}")).is_ok() {
                listening = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !listening {
            panic!("Server failed to accept connections on 127.0.0.1:{http_port} within 5s");
        }

        Self {
            process: child,
            http_port,
            port_file,
            upload_dir,
            temp_data_dir,
            seam_dir: None,
            fixed_account_password,
            test_profile_publish_token,
            test_sql_token,
        }
    }

    /// Token the harness generated to authenticate against the
    /// test-only `/api/test/profile-publish` route. Pass it as the
    /// `X-Waddle-Test-Token` header value.
    pub fn test_profile_publish_token(&self) -> &str {
        &self.test_profile_publish_token
    }

    /// WebSocket URL for the XMPP endpoint.
    pub fn ws_url(&self) -> String {
        format!("ws://127.0.0.1:{}/ws", self.http_port)
    }

    /// Base HTTP URL (no path). Useful for hitting test-only routes
    /// like `/api/test/profile-publish` that the harness gates on
    /// `WADDLE_TEST_FIXED_ACCOUNT_ENABLED=true`.
    pub fn http_base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.http_port)
    }

    /// The password for the fixed test account (username: "admin").
    pub fn fixed_account_password(&self) -> &str {
        &self.fixed_account_password
    }

    /// Send SIGTERM to the server process — the real deploy-time
    /// graceful-shutdown trigger (issue #1091). Sent via the raw
    /// syscall so the suite has no external `kill` binary dependency.
    #[allow(dead_code)]
    pub fn send_sigterm(&self) {
        let pid = self.process.id() as libc::pid_t;
        // SAFETY: pid is a live child owned by this TestServer (reaped
        // only in Drop), so the signal cannot hit a recycled pid.
        let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
        assert_eq!(rc, 0, "kill(SIGTERM) failed for pid {pid}");
    }

    /// Wait for the server process to exit on its own, polling
    /// `try_wait`. Returns `true` if it exited within `timeout`.
    #[allow(dead_code)]
    pub async fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            match self.process.try_wait() {
                Ok(Some(_status)) => return true,
                Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(error) => panic!("try_wait on waddle-server: {error}"),
            }
        }
        false
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_file(&self.port_file);
        let _ = std::fs::remove_dir_all(&self.upload_dir);
        if let Some(directory) = &self.temp_data_dir {
            let _ = std::fs::remove_dir_all(directory);
        }
        if let Some(directory) = &self.seam_dir {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

impl FailedResumeSeam {
    /// Arm exactly one claimed SM stream for the post-publication test gap.
    pub fn arm_stream(&self, stream_id: &str) {
        std::fs::write(&self.arm_file, stream_id).expect("arm failed-resume seam");
    }

    /// Hold an old-binding queue reservation across failed resume and rebind.
    pub fn arm_stream_with_reservation(&self, stream_id: &str) {
        std::fs::write(&self.arm_file, format!("{stream_id}\nhold-reservation"))
            .expect("arm failed-resume reservation seam");
    }

    /// Queue an accepted frame on the failed resume's exact binding.
    pub fn arm_stream_with_accepted_frame(&self, stream_id: &str) {
        std::fs::write(&self.arm_file, format!("{stream_id}\nqueue-accepted-frame"))
            .expect("arm failed-resume accepted-frame seam");
    }

    /// Wait for an exact event line written by the server process.
    pub async fn wait_for_event(&self, expected: &str) -> Result<(), String> {
        let waited = timeout(Duration::from_secs(20), async {
            loop {
                let events = tokio::fs::read_to_string(&self.events_file)
                    .await
                    .unwrap_or_default();
                if events.lines().any(|event| event == expected) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        if waited.is_err() {
            let events = tokio::fs::read_to_string(&self.events_file)
                .await
                .unwrap_or_default();
            return Err(format!(
                "timed out waiting for {expected:?}; events: {events:?}"
            ));
        }
        Ok(())
    }

    /// Let the server inject the claimed session's replay gap and continue
    /// the normal XEP-0198 finalization path.
    pub fn continue_finalization(&self) {
        std::fs::write(&self.continue_file, "continue").expect("continue failed-resume seam");
    }

    /// Release the stale owner-gated cleanup after the replacement binding
    /// has already exchanged traffic on the same physical WebSocket.
    pub fn release_stale_cleanup(&self) {
        std::fs::write(&self.cleanup_release_file, "release")
            .expect("release stale failed-resume cleanup");
    }
}

// ---------------------------------------------------------------------------
// WebSocket XMPP client
// ---------------------------------------------------------------------------

/// A WebSocket XMPP client for integration tests.
pub struct WsXmppClient {
    /// `pub(crate)` so suites with frame-level needs (the RFC 7395
    /// keepalive tests observe raw `Ping`/`Close` control frames,
    /// which [`Self::recv_timeout`] deliberately treats as errors)
    /// can poll the stream directly with their own local helpers —
    /// keeping this shared harness free of per-suite methods that
    /// would be dead code in every other test binary.
    pub(crate) ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    pub full_jid: Option<String>,
}

impl WsXmppClient {
    /// Connect to a WebSocket XMPP endpoint, authenticate, and bind a resource.
    pub async fn connect_and_auth(
        url: &str,
        domain: &str,
        username: &str,
        password: &str,
        resource: &str,
    ) -> Result<Self, String> {
        // Retry connection a few times — under parallel test load the server
        // may need a moment after the port file is written before it starts
        // accepting WebSocket upgrades.
        let mut last_err = String::new();
        for _ in 0..5 {
            match Self::connect(url).await {
                Ok(mut client) => {
                    client.authenticate(domain, username, password).await?;
                    client.bind(resource).await?;
                    return Ok(client);
                }
                Err(e) => {
                    last_err = e;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
        Err(last_err)
    }

    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_host(url, "localhost").await
    }

    /// [`Self::connect_and_auth`] with `host` as the upgrade's HTTP `Host`,
    /// which selects the tenant of a multi-tenant server.
    pub async fn connect_and_auth_with_host(
        url: &str,
        host: &str,
        domain: &str,
        username: &str,
        password: &str,
        resource: &str,
    ) -> Result<Self, String> {
        let mut client = Self::connect_with_host(url, host).await?;
        client.authenticate(domain, username, password).await?;
        client.bind(resource).await?;
        Ok(client)
    }

    /// Connect with `host` as the upgrade's HTTP `Host`.
    pub async fn connect_with_host(url: &str, host: &str) -> Result<Self, String> {
        let request = tungstenite::http::Request::builder()
            .uri(url)
            .header("Sec-WebSocket-Protocol", "xmpp")
            .header("Host", host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tungstenite::handshake::client::generate_key(),
            )
            .body(())
            .map_err(|e| format!("Failed to build request: {e}"))?;

        let (ws, _) = connect_async(request)
            .await
            .map_err(|e| format!("WebSocket connect failed: {e}"))?;

        Ok(Self { ws, full_jid: None })
    }

    pub async fn authenticate(
        &mut self,
        domain: &str,
        username: &str,
        password: &str,
    ) -> Result<(), String> {
        // Open stream
        self.send(&format!(
            r#"<open xmlns="urn:ietf:params:xml:ns:xmpp-framing" to="{domain}" />"#
        ))
        .await?;
        let _open = self.recv().await?;
        let features = self.recv().await?;
        if !features.contains("SCRAM-SHA-256") {
            return Err(format!("Server does not offer SCRAM-SHA-256: {features}"));
        }

        // Client-first
        let client_nonce = BASE64_STANDARD.encode(rand::random::<[u8; 18]>());
        let client_first_bare = format!("n={username},r={client_nonce}");
        let client_first = format!("n,,{client_first_bare}");
        let auth_b64 = BASE64_STANDARD.encode(client_first.as_bytes());
        self.send(&format!(
            r#"<auth xmlns="urn:ietf:params:xml:ns:xmpp-sasl" mechanism="SCRAM-SHA-256">{auth_b64}</auth>"#
        ))
        .await?;

        // Challenge
        let challenge_frame = self.recv().await?;
        let challenge_b64 = extract_element_text(&challenge_frame, "challenge")
            .ok_or_else(|| format!("No challenge received: {challenge_frame}"))?;
        let server_first = String::from_utf8(
            BASE64_STANDARD
                .decode(&challenge_b64)
                .map_err(|e| format!("Bad base64 in challenge: {e}"))?,
        )
        .map_err(|e| format!("Bad UTF-8 in challenge: {e}"))?;

        // Parse server-first
        let params: HashMap<&str, &str> = server_first
            .split(',')
            .filter_map(|p| p.split_once('='))
            .collect();
        let combined_nonce = params.get("r").ok_or("Missing nonce")?.to_string();
        let salt = BASE64_STANDARD
            .decode(params.get("s").ok_or("Missing salt")?)
            .map_err(|e| format!("Bad salt: {e}"))?;
        let iterations: u32 = params
            .get("i")
            .ok_or("Missing iterations")?
            .parse()
            .map_err(|e| format!("Bad iterations: {e}"))?;

        // Compute SCRAM proof
        let salted_password = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
        let client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = sha256(&client_key);
        let channel_binding = BASE64_STANDARD.encode(b"n,,");
        let client_final_without_proof = format!("c={channel_binding},r={combined_nonce}");
        let auth_message =
            format!("{client_first_bare},{server_first},{client_final_without_proof}");
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let client_proof: Vec<u8> = client_key
            .iter()
            .zip(client_signature.iter())
            .map(|(a, b)| a ^ b)
            .collect();
        let proof_b64 = BASE64_STANDARD.encode(&client_proof);
        let client_final = format!("{client_final_without_proof},p={proof_b64}");
        let response_b64 = BASE64_STANDARD.encode(client_final.as_bytes());

        self.send(&format!(
            r#"<response xmlns="urn:ietf:params:xml:ns:xmpp-sasl">{response_b64}</response>"#
        ))
        .await?;

        let result = self.recv().await?;
        if !result.contains("<success") {
            return Err(format!("SCRAM auth failed: {result}"));
        }

        // Re-open stream after SASL success
        self.send(&format!(
            r#"<open xmlns="urn:ietf:params:xml:ns:xmpp-framing" to="{domain}" />"#
        ))
        .await?;
        let _open = self.recv().await?;
        let _features = self.recv().await?;

        Ok(())
    }

    pub async fn bind(&mut self, resource: &str) -> Result<String, String> {
        let bind_id = format!("bind-{}", uuid::Uuid::new_v4());
        self.send(&format!(
            r#"<iq type="set" id="{bind_id}"><bind xmlns="urn:ietf:params:xml:ns:xmpp-bind"><resource>{resource}</resource></bind></iq>"#
        ))
        .await?;

        let response = self.recv().await?;
        let jid = extract_element_text(&response, "jid")
            .ok_or_else(|| format!("No JID in bind response: {response}"))?;
        self.full_jid = Some(jid.clone());
        Ok(jid)
    }

    pub async fn send(&mut self, xml: &str) -> Result<(), String> {
        self.ws
            .send(tungstenite::Message::Text(xml.to_string().into()))
            .await
            .map_err(|e| format!("Send failed: {e}"))
    }

    /// Queue several raw frames and flush them together, so the server finds
    /// them in its socket buffer at once instead of one per round trip.
    pub async fn send_raw_burst(
        &mut self,
        frames: impl IntoIterator<Item = tungstenite::Message>,
    ) -> Result<(), String> {
        for frame in frames {
            self.ws
                .feed(frame)
                .await
                .map_err(|e| format!("Feed failed: {e}"))?;
        }
        self.ws
            .flush()
            .await
            .map_err(|e| format!("Flush failed: {e}"))
    }

    pub async fn recv(&mut self) -> Result<String, String> {
        self.recv_timeout(RECV_TIMEOUT).await
    }

    /// Receive one raw WebSocket frame — control frames included.
    ///
    /// Suites observing server-initiated `Ping`/`Close` frames need the
    /// raw stream, which `recv_timeout` deliberately treats as errors.
    /// Polling also lets tokio-tungstenite flush its automatic `Pong`
    /// replies, so a client driven by this helper behaves like a
    /// healthy browser. `Ok(None)` means the stream ended.
    pub async fn recv_raw_timeout(
        &mut self,
        dur: Duration,
    ) -> Result<Option<tungstenite::Message>, String> {
        match timeout(dur, self.ws.next()).await {
            Ok(Some(Ok(message))) => Ok(Some(message)),
            Ok(Some(Err(e))) => Err(format!("WebSocket error: {e}")),
            Ok(None) => Ok(None),
            Err(_) => Err("Timeout waiting for raw frame".to_string()),
        }
    }

    pub async fn recv_timeout(&mut self, dur: Duration) -> Result<String, String> {
        match timeout(dur, self.ws.next()).await {
            Ok(Some(Ok(tungstenite::Message::Text(text)))) => Ok(text.to_string()),
            Ok(Some(Ok(other))) => Err(format!("Unexpected message type: {other:?}")),
            Ok(Some(Err(e))) => Err(format!("WebSocket error: {e}")),
            Ok(None) => Err("WebSocket stream ended".to_string()),
            Err(_) => Err("Timeout waiting for message".to_string()),
        }
    }

    /// Receive frames until one matches the predicate. Returns all collected frames.
    pub async fn recv_until<F: Fn(&str) -> bool>(
        &mut self,
        predicate: F,
    ) -> Result<Vec<String>, String> {
        let mut frames = Vec::new();
        loop {
            let frame = self.recv().await?;
            let done = predicate(&frame);
            frames.push(frame);
            if done {
                return Ok(frames);
            }
        }
    }

    /// Receive the first frame matching a predicate, discarding others.
    pub async fn recv_matching<F: Fn(&str) -> bool>(
        &mut self,
        predicate: F,
    ) -> Result<String, String> {
        loop {
            let frame = self.recv().await?;
            if predicate(&frame) {
                return Ok(frame);
            }
        }
    }

    /// Receive the first frame matching a predicate under one overall
    /// budget instead of the 10-second per-frame receive timeout.
    ///
    /// For load-sensitive multi-node suites (issue #1627): the budget
    /// spans the whole wait, and a timeout error carries every frame
    /// that was discarded while waiting, so a genuinely misrouted
    /// stanza is distinguishable from slow delivery on a saturated
    /// runner.
    pub async fn recv_matching_within<F: Fn(&str) -> bool>(
        &mut self,
        budget: Duration,
        predicate: F,
    ) -> Result<String, String> {
        let deadline = tokio::time::Instant::now() + budget;
        let mut skipped: Vec<String> = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "Timeout waiting for matching frame after {budget:?}; \
                     {} non-matching frames were discarded: {skipped:?}",
                    skipped.len()
                ));
            }
            match self.recv_timeout(remaining).await {
                Ok(frame) => {
                    if predicate(&frame) {
                        return Ok(frame);
                    }
                    skipped.push(frame);
                }
                Err(error) => {
                    return Err(format!(
                        "{error} (budget {budget:?}; {} non-matching frames \
                         were discarded: {skipped:?})",
                        skipped.len()
                    ));
                }
            }
        }
    }

    pub async fn close(self) -> Result<(), String> {
        self.close_within(Duration::from_secs(2)).await
    }

    /// Close the stream, waiting up to `budget` for the server's `<close/>`.
    ///
    /// The server answers a close after the stanzas this client sent before
    /// it. A client that sent stanzas whose handling can wait on another
    /// cluster node needs more than [`Self::close`]'s two seconds.
    pub async fn close_within(mut self, budget: Duration) -> Result<(), String> {
        let close =
            xmpp_parsers::minidom::Element::builder("close", "urn:ietf:params:xml:ns:xmpp-framing")
                .build();
        let mut close_xml = Vec::new();
        close
            .write_to(&mut close_xml)
            .map_err(|error| format!("XMPP close serialization failed: {error}"))?;
        let close_xml = String::from_utf8(close_xml)
            .map_err(|error| format!("XMPP close serialization emitted invalid UTF-8: {error}"))?;
        self.send(&close_xml).await?;
        timeout(budget, async {
            while let Some(message) = self.ws.next().await {
                match message {
                    Ok(tungstenite::Message::Text(text)) if text.contains("<close") => {
                        return Ok(());
                    }
                    Ok(tungstenite::Message::Text(text))
                        if text.contains("<stream:error") =>
                    {
                        // A stream-level error during close is a protocol
                        // violation we want the test to surface, not a
                        // benign in-flight stanza we should drain.
                        return Err(format!(
                            "Stream error during close handshake: {text}"
                        ));
                    }
                    Ok(tungstenite::Message::Text(text))
                        if is_in_flight_sm_request(&text) =>
                    {
                        // An SM request queued before the peer received our
                        // close can still arrive on its open outbound stream.
                        // RFC 6120 section 4.4 forbids sending more XML after
                        // our close, so drain it without replying with an ack.
                        // The overall close deadline still bounds this wait.
                        continue;
                    }
                    Ok(tungstenite::Message::Text(text))
                        if text.starts_with("<message")
                            || text.starts_with("<presence")
                            || text.starts_with("<iq") =>
                    {
                        // In-flight stanzas can still arrive between our
                        // `</close>` and the server's ack — for example,
                        // an `unavailable` MUC presence broadcast from
                        // another occupant whose own teardown is being
                        // processed concurrently. The XMPP spec doesn't
                        // forbid the server from delivering already-queued
                        // stanzas during the close handshake, so drain
                        // them rather than failing the scenario.
                        continue;
                    }
                    Ok(tungstenite::Message::Text(text)) => {
                        // Unknown text frame that isn't a close ack, a
                        // known stanza, or a stream:error. Surface it so
                        // unexpected protocol behavior fails loudly.
                        return Err(format!(
                            "Unexpected text frame while waiting for XMPP close acknowledgement: {text}"
                        ));
                    }
                    Ok(tungstenite::Message::Close(_)) => {
                        return Err("WebSocket closed before XMPP close acknowledgement".into());
                    }
                    Err(error) => return Err(format!("WebSocket close receive failed: {error}")),
                    Ok(_) => {}
                }
            }
            Err("WebSocket ended before XMPP close acknowledgement".into())
        })
        .await
        .map_err(|_| "Timed out waiting for XMPP close acknowledgement".to_string())??;
        self.ws
            .close(None)
            .await
            .map_err(|error| format!("WebSocket close send failed: {error}"))?;
        timeout(Duration::from_secs(2), async {
            while let Some(message) = self.ws.next().await {
                match message {
                    Ok(tungstenite::Message::Close(_)) => return Ok(()),
                    Ok(tungstenite::Message::Text(text)) if text.contains("<stream:error") => {
                        return Err(format!(
                            "Stream error after WebSocket close request: {text}"
                        ));
                    }
                    Ok(tungstenite::Message::Text(text))
                        if text.starts_with("<message")
                            || text.starts_with("<presence")
                            || text.starts_with("<iq") =>
                    {
                        // Same rationale as above: any stanza arriving
                        // after our `<close/>` ack but before the WS
                        // close frame is an in-flight reflection of
                        // another occupant's teardown — drain.
                        continue;
                    }
                    Ok(tungstenite::Message::Text(text)) => {
                        return Err(format!(
                            "Unexpected text frame after WebSocket close request: {text}"
                        ));
                    }
                    // Once the XMPP close ack has been received and the
                    // WebSocket close frame has been sent, a peer-side TCP
                    // reset is equivalent to the connection being gone.
                    Err(_) => return Ok(()),
                    Ok(_) => {}
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| "Timed out waiting for WebSocket close".to_string())?
    }
}

fn is_in_flight_sm_request(text: &str) -> bool {
    // minidom overwrites duplicate namespace declarations. Check the raw
    // attributes first, before those malformed declarations can be lost.
    let mut reader = Reader::from_str(text);
    loop {
        match reader.read_event() {
            Ok(Event::Start(element) | Event::Empty(element))
                if element.attributes().any(|attribute| attribute.is_err()) =>
            {
                return false;
            }
            Ok(Event::Eof) => break,
            Err(_) => return false,
            Ok(_) => {}
        }
    }
    let mut remaining = text.as_bytes();
    let Ok(element) = xmpp_parsers::minidom::Element::from_reader(&mut remaining) else {
        return false;
    };
    // minidom stops at the first root element. Reject trailing data as well
    // as attributes or content, which XEP-0198's empty <r/> does not permit.
    remaining.is_empty()
        && element.is("r", xmpp_parsers::ns::SM)
        && element.attrs().is_empty()
        && element.nodes().next().is_none()
}

pub async fn disco_info_query(
    client: &mut WsXmppClient,
    to: &str,
    id: &str,
) -> Result<String, String> {
    client
        .send(&format!(
            r#"<iq xmlns="jabber:client" type="get" id="{id}" to="{to}"><query xmlns="http://jabber.org/protocol/disco#info"/></iq>"#
        ))
        .await?;
    client.recv_matching(|frame| frame.contains(id)).await
}

pub async fn version_query(
    client: &mut WsXmppClient,
    to: &str,
    id: &str,
) -> Result<String, String> {
    client
        .send(&format!(
            r#"<iq xmlns="jabber:client" type="get" id="{id}" to="{to}"><query xmlns="jabber:iq:version"/></iq>"#
        ))
        .await?;
    client.recv_matching(|frame| frame.contains(id)).await
}

pub async fn entity_time_query(
    client: &mut WsXmppClient,
    to: &str,
    id: &str,
) -> Result<String, String> {
    client
        .send(&format!(
            r#"<iq xmlns="jabber:client" type="get" id="{id}" to="{to}"><time xmlns="urn:xmpp:time"/></iq>"#
        ))
        .await?;
    client.recv_matching(|frame| frame.contains(id)).await
}

pub async fn last_activity_query(
    client: &mut WsXmppClient,
    to: &str,
    id: &str,
) -> Result<String, String> {
    client
        .send(&format!(
            r#"<iq xmlns="jabber:client" type="get" id="{id}" to="{to}"><query xmlns="jabber:iq:last"/></iq>"#
        ))
        .await?;
    client.recv_matching(|frame| frame.contains(id)).await
}

// ---------------------------------------------------------------------------
// Crypto helpers
// ---------------------------------------------------------------------------

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> Vec<u8> {
    pbkdf2::pbkdf2_array::<HmacSha256, 32>(password, salt, iterations)
        .expect("PBKDF2 output length is valid")
        .to_vec()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

// ---------------------------------------------------------------------------
// XML helpers
// ---------------------------------------------------------------------------

pub fn extract_element_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start_idx = xml.find(&open)?;
    let rest = &xml[start_idx..];
    let content_start = rest.find('>')? + 1;
    let content = &rest[content_start..];
    let end_idx = content.find(&close)?;
    Some(content[..end_idx].trim().to_string())
}

pub fn extract_attr_after(xml: &str, marker: &str, attr: &str) -> Option<String> {
    let start = xml.find(marker)?;
    let tail = &xml[start..];
    let double = format!("{attr}=\"");
    if let Some(attr_start) = tail.find(&double).map(|idx| idx + double.len()) {
        let rest = &tail[attr_start..];
        return rest.find('"').map(|end| rest[..end].to_string());
    }
    let single = format!("{attr}='");
    if let Some(attr_start) = tail.find(&single).map(|idx| idx + single.len()) {
        let rest = &tail[attr_start..];
        return rest.find('\'').map(|end| rest[..end].to_string());
    }
    None
}

/// The part of a server's stderr that says why it exited before it was ready.
///
/// `main` returns an `anyhow::Error`, printed as `Error: ...` with its causes
/// and, when `RUST_BACKTRACE` is set (as in CI), a long backtrace after them.
/// The error and its causes are kept, with the lines just before it, and the
/// backtrace is dropped; without an `Error:` line the last lines are kept.
fn startup_error_report(stderr: &str) -> String {
    const CONTEXT: usize = 20;
    let lines: Vec<&str> = stderr.lines().collect();
    let Some(start) = lines.iter().rposition(|line| line.starts_with("Error: ")) else {
        let from = lines.len().saturating_sub(40);
        return lines[from..].join("\n");
    };
    let end = lines[start..]
        .iter()
        .position(|line| line.trim() == "Stack backtrace:")
        .map_or(lines.len(), |offset| start + offset);
    lines[start.saturating_sub(CONTEXT)..end].join("\n")
}

#[cfg(test)]
mod tests {
    use super::startup_error_report;

    #[test]
    fn the_report_keeps_the_error_and_drops_the_backtrace() {
        let stderr = "INFO starting\n\
                      Error: provisioning alice@localhost failed\n\
                      \n\
                      Caused by:\n    the JID is retired\n\
                      \n\
                      Stack backtrace:\n   0: frame\n   1: frame\n";
        let report = startup_error_report(stderr);
        assert!(report.contains("INFO starting"));
        assert!(report.contains("the JID is retired"));
        assert!(!report.contains("frame"));
    }

    #[test]
    fn without_an_error_line_the_report_is_the_tail() {
        let stderr: String = (0..100).map(|n| format!("line {n}\n")).collect();
        let report = startup_error_report(&stderr);
        assert!(report.starts_with("line 60"));
        assert!(report.ends_with("line 99"));
    }
}

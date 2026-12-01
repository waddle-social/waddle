//! The fenced SpiceDB projection of canonical host grants (ADR-0020 D5,
//! first slice) and its recovery.
//!
//! Every case runs the production permission backend against a disposable
//! SpiceDB and the canonical store against PostgreSQL: the first projection
//! of a fresh namespace, a grant that becomes effective only after its
//! projection is verified and activated, recovery by another replica after
//! the first one stopped at each stage, a lost and a never-sent projection
//! write, a delayed writer that cannot apply an older grant after a newer
//! revoke, projection states that are never written over, the refusal of
//! legacy tuple writes for an enrolled scope, and a projection read that
//! does not answer while the permission actor keeps serving.
//!
//! The cases are `#[ignore]`d like the other `live_spicedb_` suites: they
//! need `WADDLE_TEST_SPICEDB_ENDPOINT`, `WADDLE_TEST_SPICEDB_PRESHARED_KEY`
//! and `WADDLE_TEST_SPICEDB_DISPOSABLE=1`, and a PostgreSQL test cluster.
//! A replica here is a store on its own connection pool with its own
//! permission actor; nothing is shared between two replicas but the two
//! stores they talk to. The recovery case runs its replicas as separate
//! processes of this test binary: one records a grant and exits abruptly
//! after a given stage, and another starts afterwards and recovers.
#![cfg(feature = "test-support")]

// The shared fixtures serve several host-grant suites; this binary uses a
// subset of each.
#[allow(dead_code)]
#[path = "host_grant_revocation_support/mod.rs"]
mod host_grant_revocation_support;
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;
#[path = "host_grant_support/live_spicedb.rs"]
mod live_spicedb;
#[path = "host_grant_projection/protected_space_contents.rs"]
mod protected_space_contents;
#[path = "host_grant_projection/protected_space_events.rs"]
mod protected_space_events;
#[path = "host_grant_projection/protected_space_remote_deletion.rs"]
mod protected_space_remote_deletion;
#[path = "host_grant_projection/protected_space_subscriptions.rs"]
mod protected_space_subscriptions;
#[allow(dead_code, unused_imports)]
#[path = "s2s_inbound_muc_support/mod.rs"]
mod s2s_inbound_muc_support;

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use host_grant_support::{
    bare, issuance_policy, refusal, room_submission, served, subject, GrantFixture, OWNER, PEER,
    PEER_RESOURCE, SENDER,
};
use kameo::actor::{ActorRef, Spawn};
use kameo::error::SendError;
use prescience::{
    Client, Consistency, ObjectReference, Relationship, RelationshipFilter, RelationshipUpdate,
    SubjectReference,
};
use tokio::sync::Mutex;
use waddle_server::config::SpiceDbConfig;
use waddle_server::db::{Database, DatabaseConfig, DatabaseDriver};
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::IngressDecisionClass;
use waddle_server::permissions::host_grant::{
    Activation, AdmissionState, GrantGeneration, GrantOperationId, HostGrantAction,
    HostGrantAuthority, HostGrantError, HostGrantStore, MarkerObservation, OperationOutcome,
    ProjectionContradiction, ProjectionMarker, ProjectionRefusal, ProjectionWrite, Reconciliation,
    RoomAffiliation, ScopeLifecycleId, SetAffiliation, HOST_GRANT_PROJECTION_DEFINITION,
    HOST_GRANT_PROJECTION_MARKER_RELATION,
};
use waddle_server::permissions::{
    CheckPermission, DeleteTuple, EnsureAuthzCodecIncarnation, EnsureSchema, Object, ObjectType,
    Permission, PermissionActor, PermissionError, RecordAuthzSchemaVersion, Relation,
    ReplaceExclusiveRelation, Subject, Tuple, WriteHostGrantProjection, WriteTuple,
};
use waddle_server::test_support::activate_host_grant_marker;
use waddle_server::ServerConfig;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType};

const CAROL: &str = "carol@example.com";

/// What a replica process does: `grant-and-stop` or `recover`.
const REPLICA_ROLE: &str = "WADDLE_HOST_GRANT_REPLICA_ROLE";
/// The PostgreSQL database of the scope the replica process serves.
const REPLICA_DATABASE: &str = "WADDLE_HOST_GRANT_REPLICA_DATABASE";
const REPLICA_LIFECYCLE: &str = "WADDLE_HOST_GRANT_REPLICA_LIFECYCLE";
const REPLICA_ROOM: &str = "WADDLE_HOST_GRANT_REPLICA_ROOM";
/// The account a `grant-and-stop` replica grants membership to.
const REPLICA_ACCOUNT: &str = "WADDLE_HOST_GRANT_REPLICA_ACCOUNT";
/// The last stage a `grant-and-stop` replica completes before it exits.
const REPLICA_STAGE: &str = "WADDLE_HOST_GRANT_REPLICA_STAGE";
/// Exit status of a replica process that stopped where it was told to.
const REPLICA_STOPPED: i32 = 86;
/// The stages a grant passes, in order: its PostgreSQL commit, its
/// projection write, the verification read and the activation.
const STAGES: [&str; 4] = [
    "after-commit",
    "after-write",
    "after-verification",
    "after-activation",
];

// Live tests share one SpiceDB with the other `spicedb-live` binaries, which
// empty it, so they run one at a time: this lock serializes them within the
// binary, and the nextest group serializes them across binaries.
static LIVE_SPICEDB: Mutex<()> = Mutex::const_new(());

/// One enrolled scope in a private PostgreSQL database, and the disposable
/// SpiceDB, emptied and started as a server starts it.
struct Live {
    fixture: GrantFixture,
    config: ServerConfig,
    raw: Client,
}

impl Live {
    /// A replica's permission actor: the production backend, started with
    /// the server's three startup steps and guarding `store`'s scopes.
    async fn actor(&self, store: &HostGrantStore) -> ActorRef<PermissionActor> {
        let backend = PermissionActor::from_server_config(&self.config)
            .await
            .expect("production SpiceDB backend");
        assert_eq!(backend.backend_name(), "spicedb");
        let actor = PermissionActor::spawn(
            backend
                .with_tenant_resolver(waddle_server::test_support::host_grant_tenant_resolver(&[]))
                .with_host_grant_store(store.clone()),
        );
        actor.ask(EnsureSchema).await.expect("built-in schema");
        actor
            .ask(EnsureAuthzCodecIncarnation)
            .await
            .expect("codec incarnation");
        actor
            .ask(RecordAuthzSchemaVersion)
            .await
            .expect("schema version");
        actor
    }

    /// A production actor that does not carry the scope guard, as a binary
    /// built before the host-grant authority would run.
    async fn unguarded_actor(&self) -> ActorRef<PermissionActor> {
        let backend = PermissionActor::from_server_config(&self.config)
            .await
            .expect("production SpiceDB backend");
        PermissionActor::spawn(backend)
    }

    /// The authorization object of the scope's room: its canonical JID.
    fn channel(&self) -> Object {
        Object::new(ObjectType::Channel, self.fixture.scope.room.as_str())
    }

    /// The marker relationships SpiceDB holds for the fixture's lifecycle,
    /// as stamps.
    async fn stamps(&self) -> Vec<String> {
        let mut stream = self
            .raw
            .read_relationships(
                RelationshipFilter::new(HOST_GRANT_PROJECTION_DEFINITION)
                    .resource_id(self.fixture.scope.lifecycle.to_storage()),
            )
            .consistency(Consistency::FullyConsistent)
            .send()
            .await
            .expect("read markers");
        let mut stamps = Vec::new();
        while let Some(item) = stream.next().await {
            let relationship = item.expect("marker row").relationship;
            assert_eq!(relationship.relation, HOST_GRANT_PROJECTION_MARKER_RELATION);
            stamps.push(relationship.subject.object().object_id().to_owned());
        }
        stamps.sort();
        stamps
    }

    fn marker_relationship(&self, stamp: &str) -> Relationship {
        Self::marker_relationship_of(self.fixture.scope.lifecycle, stamp)
    }

    fn marker_relationship_of(lifecycle: ScopeLifecycleId, stamp: &str) -> Relationship {
        Relationship::new(
            ObjectReference::new(HOST_GRANT_PROJECTION_DEFINITION, lifecycle.to_storage())
                .expect("marker resource"),
            HOST_GRANT_PROJECTION_MARKER_RELATION,
            SubjectReference::new(
                ObjectReference::new(HOST_GRANT_PROJECTION_DEFINITION, stamp)
                    .expect("marker stamp"),
                None::<String>,
            )
            .expect("marker subject"),
        )
    }

    /// Replace whatever markers the lifecycle holds by `stamps`, verbatim.
    /// One request states a relationship once: a marker that stays is
    /// touched and not deleted as well.
    async fn set_stamps(&self, stamps: &[String]) {
        let mut updates: Vec<RelationshipUpdate> = self
            .stamps()
            .await
            .iter()
            .filter(|held| !stamps.contains(held))
            .map(|stamp| RelationshipUpdate::delete(self.marker_relationship(stamp)))
            .collect();
        updates.extend(
            stamps
                .iter()
                .map(|stamp| RelationshipUpdate::touch(self.marker_relationship(stamp))),
        );
        if !updates.is_empty() {
            self.raw
                .write_relationships(updates)
                .await
                .expect("raw marker write");
        }
    }

    /// The marker the canonical store expects in the projection now.
    async fn current_marker(&self) -> ProjectionMarker {
        self.fixture
            .store
            .projection_plan(self.fixture.scope.lifecycle)
            .await
            .expect("projection plan")
            .marker()
            .clone()
    }

    async fn close(self) {
        self.fixture.close().await;
    }
}

/// What SpiceDB itself answers for a channel permission. It is read
/// through a permission actor without the host-grant guard: a guarded
/// actor answers no legacy read of an enrolled scope's objects.
async fn spicedb_allows(
    live: &Live,
    account: &str,
    permission: Permission,
    channel: &Object,
) -> bool {
    live.unguarded_actor()
        .await
        .ask(CheckPermission {
            subject: Subject::user(account),
            permission,
            object: channel.clone(),
        })
        .await
        .expect("permission check")
        .allowed
}

async fn sql_admits(fixture: &GrantFixture, account: &str, action: HostGrantAction) -> bool {
    fixture
        .store
        .candidate_admission(&fixture.scope.room, &subject(account), action, &served())
        .await
        .expect("candidate admission")
        .admitted
}

/// The marker a present, well-formed observation holds.
fn observed_marker(observation: MarkerObservation) -> ProjectionMarker {
    match observation {
        MarkerObservation::Present(marker) => marker,
        other => panic!("expected a marker, observed {other:?}"),
    }
}

enum SpaceExercise {
    MembershipAndDiscovery,
    Subscription,
    BookmarkEvents,
}

/// A TCP relay in front of the disposable SpiceDB that can stop forwarding,
/// so that a request sent through it stays unanswered until its deadline.
struct StallableRelay {
    endpoint: String,
    stalled: Arc<std::sync::atomic::AtomicBool>,
    accept: tokio::task::JoinHandle<()>,
}

impl StallableRelay {
    async fn start(upstream_endpoint: &str) -> Self {
        let upstream = upstream_endpoint
            .strip_prefix("http://")
            .expect("the disposable SpiceDB endpoint is a plaintext http:// URL")
            .trim_end_matches('/')
            .to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("relay listener");
        let endpoint = format!("http://{}", listener.local_addr().expect("relay address"));
        let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accept = tokio::spawn({
            let stalled = Arc::clone(&stalled);
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    let Ok(server) = tokio::net::TcpStream::connect(&upstream).await else {
                        continue;
                    };
                    let (client_read, client_write) = client.into_split();
                    let (server_read, server_write) = server.into_split();
                    tokio::spawn(Self::forward(
                        client_read,
                        server_write,
                        Arc::clone(&stalled),
                    ));
                    tokio::spawn(Self::forward(
                        server_read,
                        client_write,
                        Arc::clone(&stalled),
                    ));
                }
            }
        });
        Self {
            endpoint,
            stalled,
            accept,
        }
    }

    /// Copy one direction of a connection, holding what was read for as
    /// long as the relay is stalled.
    async fn forward(
        mut from: tokio::net::tcp::OwnedReadHalf,
        mut to: tokio::net::tcp::OwnedWriteHalf,
        stalled: Arc<std::sync::atomic::AtomicBool>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buffer = vec![0_u8; 16 * 1024];
        loop {
            let read = match from.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            // The flag is the condition; the interval only spaces the polls.
            while stalled.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if to.write_all(&buffer[..read]).await.is_err() {
                return;
            }
        }
    }

    fn stall(&self, stalled: bool) {
        self.stalled
            .store(stalled, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for StallableRelay {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// Run this test binary's replica entry as a separate process serving the
/// fixture's scope, and wait for it to exit.
async fn replica_process(live: &Live, role: &str, vars: &[(&str, String)]) -> std::process::Output {
    let mut command =
        tokio::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .args([
            "--exact",
            "host_grant_projection::live_spicedb_replica_process_entry",
            "--ignored",
            "--nocapture",
        ])
        .env(REPLICA_ROLE, role)
        .env(REPLICA_DATABASE, live.fixture.ingress.db.database_url())
        .env(REPLICA_LIFECYCLE, live.fixture.scope.lifecycle.to_storage())
        .env(REPLICA_ROOM, live.fixture.scope.room.as_str())
        .kill_on_drop(true);
    for (name, value) in vars {
        command.env(name, value);
    }
    tokio::time::timeout(Duration::from_secs(180), command.output())
        .await
        .expect("the replica process exceeded its deadline")
        .expect("run the replica process")
}

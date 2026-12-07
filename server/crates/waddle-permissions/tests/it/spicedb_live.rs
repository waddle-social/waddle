//! Shared disposable-SpiceDB test harness for live `waddle-permissions` suites.

use futures::StreamExt;
use kameo::actor::{ActorRef, Spawn};
use prescience::{
    Client, Consistency, ObjectReference, Relationship, RelationshipFilter, RelationshipUpdate,
    SubjectReference,
};
use tokio::sync::Mutex;
use waddle_broker_core::identity::TenantId;
use waddle_permissions::config::{AuthzConfig, SpiceDbConfig};
use waddle_permissions::{
    guarded_resource_definitions, CodecMarkerRow, EnsureSchema, PermissionActor, SchemaMarkerRow,
    AUTHZ_CODEC_MARKER_DEFINITION, AUTHZ_CODEC_MARKER_READ_LIMIT, AUTHZ_SCHEMA_MARKER_DEFINITION,
    AUTHZ_SCHEMA_MARKER_READ_LIMIT,
};

/// Live SpiceDB tests share one disposable datastore: this lock serializes tests
/// within the integration test binary, and the `spicedb-live` nextest group
/// serializes them across binaries.
pub static LIVE_SPICEDB: Mutex<()> = Mutex::const_new(());

/// The endpoint and key of the disposable SpiceDB, refusing to proceed unless
/// the operator has declared the store disposable: these tests delete every
/// relationship of the guarded definitions and both markers.
pub fn disposable_spicedb_env() -> (String, String) {
    assert_eq!(
        std::env::var("WADDLE_TEST_SPICEDB_DISPOSABLE").as_deref(),
        Ok("1"),
        "WADDLE_TEST_SPICEDB_DISPOSABLE=1 is required: the live SpiceDB tests delete every \
         relationship of the guarded definitions and both markers, so they only run against a \
         store that is safe to wipe"
    );
    let endpoint =
        std::env::var("WADDLE_TEST_SPICEDB_ENDPOINT").expect("WADDLE_TEST_SPICEDB_ENDPOINT");
    let preshared_key = std::env::var("WADDLE_TEST_SPICEDB_PRESHARED_KEY")
        .expect("WADDLE_TEST_SPICEDB_PRESHARED_KEY");
    (endpoint, preshared_key)
}

pub fn raw_relationship(
    resource: (&str, &str),
    relation: &str,
    subject: (&str, &str),
) -> Relationship {
    Relationship::new(
        ObjectReference::new(resource.0, resource.1).expect("resource"),
        relation,
        SubjectReference::new(
            ObjectReference::new(subject.0, subject.1).expect("subject"),
            None::<String>,
        )
        .expect("subject reference"),
    )
}

pub struct LiveSpiceDb {
    pub config: AuthzConfig,
    pub client: Client,
}

impl LiveSpiceDb {
    /// An empty, unmarked store holding this build's built-in schema.
    pub async fn connect_cleared() -> Self {
        let (endpoint, preshared_key) = disposable_spicedb_env();
        let client = Client::builder(&endpoint, &preshared_key)
            .insecure(true)
            .build()
            .await
            .expect("raw SpiceDB client");
        let config = AuthzConfig {
            spicedb: Some(SpiceDbConfig {
                endpoint,
                preshared_key,
                insecure: true,
            }),
            ..Default::default()
        };
        let live = Self { config, client };
        // Drop any codec or schema-version marker, and any relationship, an
        // earlier test left, so that writing the schema is neither refused
        // nor skipped. A definition the stored schema lacks, or every
        // definition on a fresh SpiceDB, makes its delete fail; that is the
        // state wanted.
        live.clear_definitions(guarded_resource_definitions().chain([
            AUTHZ_CODEC_MARKER_DEFINITION,
            AUTHZ_SCHEMA_MARKER_DEFINITION,
        ]))
        .await;
        live.actor()
            .await
            .ask(EnsureSchema)
            .await
            .expect("built-in schema");
        for definition in guarded_resource_definitions().chain([
            AUTHZ_CODEC_MARKER_DEFINITION,
            AUTHZ_SCHEMA_MARKER_DEFINITION,
        ]) {
            live.client
                .delete_relationships(RelationshipFilter::new(definition))
                .await
                .expect("empty definition");
        }
        live
    }

    pub async fn clear_definitions<'a>(&self, definitions: impl IntoIterator<Item = &'a str>) {
        for definition in definitions {
            let _ = self
                .client
                .delete_relationships(RelationshipFilter::new(definition))
                .await;
        }
    }

    /// A fresh production backend, as one replica would build at startup.
    pub async fn actor(&self) -> ActorRef<PermissionActor> {
        let backend = PermissionActor::from_authz_config(&self.config, || {
            TenantId::parse("spicedb.example").map_err(|err| err.to_string())
        })
        .await
        .expect("production SpiceDB backend");
        assert_eq!(backend.backend_name(), "spicedb");
        PermissionActor::spawn(backend)
    }

    pub async fn connect_with_builtin_schema() -> ActorRef<PermissionActor> {
        Self::connect_cleared().await.actor().await
    }

    async fn read_marker_rows<T>(
        &self,
        definition: &str,
        limit: u32,
        build: impl Fn(String, String, String, String, Option<String>) -> T,
    ) -> Vec<T> {
        let mut stream = self
            .client
            .read_relationships(RelationshipFilter::new(definition))
            .consistency(Consistency::FullyConsistent)
            .limit(limit)
            .send()
            .await
            .expect("read SpiceDB marker rows");
        let mut rows = Vec::new();
        while let Some(item) = stream.next().await {
            let relationship = item.expect("marker row").relationship;
            rows.push(build(
                relationship.resource.object_id().to_string(),
                relationship.relation,
                relationship.subject.object().object_type().to_string(),
                relationship.subject.object().object_id().to_string(),
                relationship
                    .subject
                    .optional_relation()
                    .map(ToString::to_string),
            ));
        }
        rows
    }

    pub async fn codec_marker_rows(&self) -> Vec<CodecMarkerRow> {
        self.read_marker_rows(
            AUTHZ_CODEC_MARKER_DEFINITION,
            AUTHZ_CODEC_MARKER_READ_LIMIT,
            |resource_id, relation, subject_type, subject_id, subject_relation| CodecMarkerRow {
                resource_id,
                relation,
                subject_type,
                subject_id,
                subject_relation,
            },
        )
        .await
    }

    pub async fn schema_marker_rows(&self) -> Vec<SchemaMarkerRow> {
        self.read_marker_rows(
            AUTHZ_SCHEMA_MARKER_DEFINITION,
            AUTHZ_SCHEMA_MARKER_READ_LIMIT,
            |resource_id, relation, subject_type, subject_id, subject_relation| SchemaMarkerRow {
                resource_id,
                relation,
                subject_type,
                subject_id,
                subject_relation,
            },
        )
        .await
    }

    pub async fn stored_schema(&self) -> String {
        self.client.read_schema().await.expect("read schema").0
    }

    /// Write a relationship verbatim, bypassing the codec.
    pub async fn write_raw(&self, resource: (&str, &str), relation: &str, subject: (&str, &str)) {
        self.client
            .write_relationships(vec![RelationshipUpdate::touch(raw_relationship(
                resource, relation, subject,
            ))])
            .await
            .expect("raw write");
    }
}

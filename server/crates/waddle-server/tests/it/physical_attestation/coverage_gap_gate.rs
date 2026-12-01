//! The dark coverage inventory refuses every described target.

use std::collections::HashSet;

use waddle_server::config::{ServerConfig, SpiceDbConfig};
use waddle_server::db::physical_attestation::{
    inspect_coverage_gap_gate_v1, CoverageGapId, CoverageRefusal, CoverageTarget,
    CoverageTargetError, CoverageTargetStore, COVERAGE_GAPS_V1,
};
use waddle_server::db::DatabaseDriver;
use waddle_server::server::{ResolvedXmppDatabaseUrl, XmppConfig};

const GLOBAL: &str = "postgresql://fixture.invalid/waddle";
const STORES: [CoverageTargetStore; 7] = [
    CoverageTargetStore::Mam,
    CoverageTargetStore::Inbox,
    CoverageTargetStore::PubSub,
    CoverageTargetStore::SpacesMetadata,
    CoverageTargetStore::ChannelSpaceLinks,
    CoverageTargetStore::StreamManagement,
    CoverageTargetStore::PendingDelivery,
];

fn description() -> (ServerConfig, XmppConfig) {
    let mut server = ServerConfig::test_homeserver();
    server.spicedb = Some(SpiceDbConfig {
        endpoint: "http://fixture.invalid".to_owned(),
        preshared_key: "fixture-only".to_owned(),
        insecure: true,
    });
    server.extensions.enabled = false;
    let mut xmpp = XmppConfig::default();
    for store in STORES {
        set_location(
            &mut xmpp,
            store,
            ResolvedXmppDatabaseUrl::InheritedGlobal(GLOBAL.to_owned()),
        );
    }
    (server, xmpp)
}

fn set_location(xmpp: &mut XmppConfig, store: CoverageTargetStore, value: ResolvedXmppDatabaseUrl) {
    let location = match store {
        CoverageTargetStore::Mam => &mut xmpp.mam_database_url,
        CoverageTargetStore::Inbox => &mut xmpp.inbox_database_url,
        CoverageTargetStore::PubSub => &mut xmpp.pubsub_database_url,
        CoverageTargetStore::SpacesMetadata => &mut xmpp.spaces_metadata_database_url,
        CoverageTargetStore::ChannelSpaceLinks => &mut xmpp.channel_space_links_database_url,
        CoverageTargetStore::StreamManagement => &mut xmpp.sm_database_url,
        CoverageTargetStore::PendingDelivery => &mut xmpp.pending_delivery_database_url,
    };
    *location = value;
}

fn target<'a>(server: &'a ServerConfig, xmpp: &'a XmppConfig) -> CoverageTarget<'a> {
    CoverageTarget {
        driver: DatabaseDriver::Postgres,
        server_version_num: 170_000,
        global_database_url: GLOBAL,
        database_owner_role_oid: 10,
        schema_owner_role_oid: 11,
        server,
        xmpp,
    }
}

#[test]
fn known_gaps_are_unique_and_evidence_files_exist() {
    let expected = HashSet::from([
        CoverageGapId::JointRoleGraph,
        CoverageGapId::GlobalMigrations,
        CoverageGapId::IdentityAndSessions,
        CoverageGapId::RosterBlockingProfileUploads,
        CoverageGapId::PermissionBackend,
        CoverageGapId::Inbox,
        CoverageGapId::StreamManagement,
        CoverageGapId::PendingDelivery,
        CoverageGapId::IngressEpoch,
        CoverageGapId::ReceiptJournal,
        CoverageGapId::PubSubProjections,
        CoverageGapId::MamAndClaimPair,
        CoverageGapId::SpacesMetadata,
        CoverageGapId::ChannelSpaceLinks,
        CoverageGapId::RoomCatalog,
        CoverageGapId::MucFixtureTarget,
        CoverageGapId::MucDestroyOutbox,
        CoverageGapId::RoomEffectOutbox,
        CoverageGapId::PushRegistrations,
        CoverageGapId::PushService,
        CoverageGapId::Vapid,
        CoverageGapId::NotificationOutbox,
        CoverageGapId::NotificationActivity,
        CoverageGapId::CallTeardown,
        CoverageGapId::ExtensionData,
    ]);
    let ids: HashSet<_> = COVERAGE_GAPS_V1.iter().map(|gap| gap.id).collect();
    assert_eq!(ids.len(), COVERAGE_GAPS_V1.len(), "duplicate coverage gap");
    assert_eq!(ids, expected);
    // Evidence paths are repository-relative and all lie in the server
    // workspace. They are resolved against the workspace root rather than
    // the repository root, because the Nix test lanes unpack only the server
    // workspace. The manifest directory is read at run time: nextest
    // rewrites it when it runs an archive outside its build directory.
    let manifest_dir =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("test runner sets CARGO_MANIFEST_DIR");
    let workspace = std::path::Path::new(&manifest_dir)
        .parent()
        .expect("crates directory")
        .parent()
        .expect("server workspace");
    for gap in COVERAGE_GAPS_V1 {
        assert!(!gap.problem.is_empty());
        assert!(!gap.sources.is_empty());
        let mut evidence = String::new();
        for source in gap.sources {
            let path = source.strip_prefix("server/").unwrap_or_else(|| {
                panic!("evidence file {source} is outside the server workspace")
            });
            let text = std::fs::read_to_string(workspace.join(path))
                .unwrap_or_else(|error| panic!("cannot read evidence file {source}: {error}"));
            evidence.push_str(&text);
        }
        for example in gap.examples {
            assert!(
                evidence.contains(*example),
                "missing source evidence for {example}"
            );
        }
    }
}

#[test]
fn unsupported_version_and_build_are_refused() {
    let (server, xmpp) = description();
    let mut target = target(&server, &xmpp);
    target.driver = DatabaseDriver::Sqlite;
    assert_eq!(
        inspect_coverage_gap_gate_v1(&target),
        CoverageRefusal::Unsupported(CoverageTargetError::Postgres17Required)
    );
    target.driver = DatabaseDriver::Postgres;
    target.server_version_num = 160_000;
    assert_eq!(
        inspect_coverage_gap_gate_v1(&target),
        CoverageRefusal::Unsupported(CoverageTargetError::Postgres17Required)
    );
    target.server_version_num = 180_000;
    assert_eq!(
        inspect_coverage_gap_gate_v1(&target),
        CoverageRefusal::Unsupported(CoverageTargetError::Postgres17Required)
    );
    {
        target.server_version_num = 170_000;
        assert_eq!(
            inspect_coverage_gap_gate_v1(&target),
            CoverageRefusal::Unsupported(CoverageTargetError::ClusteringFeatureRequired)
        );
    }
}

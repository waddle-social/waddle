//! Remote principals in host-grant issuance (ADR-0020): which homes a
//! snapshot trusts and what issuance takes from it. These cases need no
//! database.
#![cfg(feature = "test-support")]

// The shared host-grant and ingress fixtures serve several suites; this one
// uses a subset of each.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;
#[allow(dead_code)]
#[path = "ingress_support.rs"]
mod ingress_support;
#[path = "host_grant_support/live_spicedb.rs"]
mod live_spicedb;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use host_grant_support::{
    bare, issuance_policy, room_submission, sealed_manifest, served, subject, GrantFixture, OWNER,
    PEER, PEER_RESOURCE, SENDER,
};
use kameo::actor::Spawn;
use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, CertificateRevocationListParams,
    DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyIdMethod, KeyPair,
    KeyUsagePurpose, SerialNumber,
};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::UnixTime;
use rustls::time_provider::TimeProvider;
use tempfile::TempDir;
use uuid::Uuid;
use waddle_server::config::SpiceDbConfig;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::IngressDecisionClass;
use waddle_server::permissions::host_grant::{
    affiliation_allows, Activation, AdmissionDenial, EnrolledScopes, FederationSnapshot,
    HostGrantAction, HostGrantAttachment, HostGrantAuthority, HostGrantError, HostGrantGate,
    HostGrantStore, IssuanceBasis, IssuancePolicy, IssuanceRefusal, MutationReceipt, NoSeats,
    PrincipalEvidence, PrincipalPolicy, PrincipalWitness, Reconciliation, RemoteRefusal,
    RoomAcceptance, RoomAdmission, RoomAffiliation, RoomGate, StreamEvidence,
};
use waddle_server::permissions::{
    EnsureAuthzCodecIncarnation, EnsureSchema, PermissionActor, RecordAuthzSchemaVersion,
};
use waddle_server::s2s::config::{AdmissionRefusal, S2sConfig};
use waddle_server::s2s::conn::AuthenticationStrength;
use waddle_server::s2s::verify::{TlsSettings, TrustProfileKind};
use waddle_server::ServerConfig;
use waddle_xmpp::identity::CanonicalDomain;

/// A trusted home in every snapshot that lists one.
const TRUSTED_HOME: &str = "trusted.example";
/// An account of the trusted home holding an admin grant.
const TRUSTED_ADMIN: &str = "admin@trusted.example";
/// An account of an admitted home that is not a trusted home, holding a
/// member grant.
const REMOTE_MEMBER: &str = "guest@remote.example";
/// An account of an admitted home that is not a trusted home, whose admin
/// grant was written outside the canonical path.
const UNLISTED_ADMIN: &str = "admin@unlisted.example";
/// An account of a subdomain of the trusted home.
const SUBDOMAIN_ADMIN: &str = "admin@sub.trusted.example";
/// An account of a subdomain of a domain some snapshots denylist.
const DENIED_CHILD_MEMBER: &str = "guest@chat.parent.example";
const SERVED_CAROL: &str = "carol@example.com";

/// The fixed time the local domain's credentials and the private-CA
/// profile's certificate and CRL are checked against: 2030-06-15T00:00:00Z.
const NOW_SECS: u64 = 1_907_712_000;

#[derive(Debug)]
struct FixedTime;

impl TimeProvider for FixedTime {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(Duration::from_secs(NOW_SECS)))
    }
}

fn domain(text: &str) -> CanonicalDomain {
    CanonicalDomain::parse_exact(text).expect("canonical domain")
}

/// One S2S configuration snapshot, written as the operator writes it.
#[derive(Clone)]
struct Snapshot {
    mode: &'static str,
    allow: Vec<&'static str>,
    deny: Vec<&'static str>,
    trusted_homes: Vec<&'static str>,
    /// Domains verified under a private-CA profile.
    private_ca: Vec<&'static str>,
    require_private_ca: Vec<&'static str>,
    require_pkix: bool,
}

impl Snapshot {
    /// `allowlist` mode admitting every home these cases name except the
    /// denylisted parent's subdomain, with [`TRUSTED_HOME`] as the only
    /// trusted home, on the public-WebPKI profile.
    fn trusting() -> Self {
        Self {
            mode: "allowlist",
            allow: vec![
                TRUSTED_HOME,
                "remote.example",
                "unlisted.example",
                "sub.trusted.example",
            ],
            deny: Vec::new(),
            trusted_homes: vec![TRUSTED_HOME],
            private_ca: Vec::new(),
            require_private_ca: Vec::new(),
            require_pkix: false,
        }
    }

    /// The same snapshot after the operator removed the trusted home from
    /// the trusted-home list; it stays admitted.
    fn without_trusted_home() -> Self {
        Self {
            trusted_homes: Vec::new(),
            ..Self::trusting()
        }
    }

    /// The same snapshot after the operator removed the trusted home from
    /// the allowlist: it is still listed as a trusted home, and peer
    /// admission no longer admits it (ADR-0020 D1).
    fn without_admitted_home() -> Self {
        Self {
            allow: vec!["remote.example", "unlisted.example", "sub.trusted.example"],
            ..Self::trusting()
        }
    }

    fn toml(&self, ca: &Ca) -> String {
        let list = |entries: &[&str]| {
            let quoted: Vec<String> = entries.iter().map(|entry| format!("{entry:?}")).collect();
            format!("[{}]", quoted.join(", "))
        };
        let mut lines = vec![
            format!("generation = \"{}\"", Uuid::new_v4()),
            "local_domains = [\"example.com\"]".to_owned(),
            "peer_scope = \"public\"".to_owned(),
            // Every local domain presents credentials.
            "[[credentials]]".to_owned(),
            "domain = \"example.com\"".to_owned(),
            format!("certificate_chain = {:?}", ca.chain.display().to_string()),
            format!("private_key = {:?}", ca.key.display().to_string()),
        ];
        if !self.private_ca.is_empty() {
            lines.push("[[private_ca]]".to_owned());
            lines.push(format!("domains = {}", list(&self.private_ca)));
            lines.push(format!("anchors = [{:?}]", ca.anchor.display().to_string()));
            lines.push(format!("crls = [{:?}]", ca.crl.display().to_string()));
        }
        lines.push("[admission]".to_owned());
        lines.push(format!("mode = {:?}", self.mode));
        lines.push(format!("allow = {}", list(&self.allow)));
        lines.push(format!("deny = {}", list(&self.deny)));
        lines.push(format!("trusted_homes = {}", list(&self.trusted_homes)));
        lines.push(format!(
            "require_private_ca = {}",
            list(&self.require_private_ca)
        ));
        lines.push("[host_policy]".to_owned());
        lines.push(format!("require_pkix = {}", self.require_pkix));
        lines.join("\n")
    }

    /// Load the snapshot through the production loader and keep what
    /// host-grant decisions read.
    async fn load(&self) -> FederationSnapshot {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let ca = Ca::write(&dir);
        let path = dir.path().join("s2s.toml");
        std::fs::write(&path, self.toml(&ca)).expect("configuration file");
        let settings =
            TlsSettings::new(Arc::new(default_provider())).with_time_provider(Arc::new(FixedTime));
        let config = S2sConfig::load(&path, settings)
            .await
            .expect("the snapshot loads");
        FederationSnapshot::of(&config)
    }

    /// The principal policy of a replica serving `example.com` and running
    /// this snapshot.
    async fn principals(&self) -> PrincipalPolicy {
        PrincipalPolicy::new(served(), Some(self.load().await))
    }
}

/// A test CA's anchor and an empty, current CRL, used as a private-CA
/// profile, and the local domain's certificate chain and key it issued, as
/// PEM files.
struct Ca {
    anchor: PathBuf,
    crl: PathBuf,
    chain: PathBuf,
    key: PathBuf,
}

impl Ca {
    fn write(dir: &TempDir) -> Self {
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, "Remote principal test CA");
        let mut params = CertificateParams::default();
        params.distinguished_name = name;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        params.not_before = date_time_ymd(2030, 1, 1);
        params.not_after = date_time_ymd(2031, 1, 1);
        params.use_authority_key_identifier_extension = true;
        let key = KeyPair::generate().expect("a CA key");
        let certificate = params.self_signed(&key).expect("a CA certificate");
        let crl = CertificateRevocationListParams {
            this_update: date_time_ymd(2030, 6, 12),
            next_update: date_time_ymd(2030, 6, 19),
            crl_number: SerialNumber::from(1u64),
            issuing_distribution_point: None,
            revoked_certs: Vec::new(),
            key_identifier_method: KeyIdMethod::Sha256,
        }
        .signed_by(&certificate, &key)
        .expect("a CRL");
        let mut leaf = CertificateParams::new(vec!["example.com".to_owned()]).expect("DNS name");
        leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        leaf.not_before = date_time_ymd(2030, 6, 1);
        leaf.not_after = date_time_ymd(2030, 7, 1);
        leaf.use_authority_key_identifier_extension = true;
        let leaf_key = KeyPair::generate().expect("a leaf key");
        let leaf = leaf
            .signed_by(&leaf_key, &certificate, &key)
            .expect("a leaf certificate");
        let write = |file: &str, contents: String| {
            let path = dir.path().join(file);
            std::fs::write(&path, contents).expect("PEM file");
            path
        };
        Self {
            anchor: write("ca.pem", certificate.pem()),
            crl: write("ca.crl.pem", crl.pem().expect("PEM")),
            chain: write("example.com.chain.pem", leaf.pem()),
            key: write("example.com.key.pem", leaf_key.serialize_pem()),
        }
    }
}

/// A request that arrived on a stream authenticated by SASL EXTERNAL after
/// its certificate verified under `profile`.
fn pkix(profile: TrustProfileKind) -> PrincipalEvidence {
    PrincipalEvidence::Stream(StreamEvidence::for_test(
        AuthenticationStrength::Pkix,
        Some(profile),
    ))
}

/// A request that arrived on a stream authenticated by Server Dialback,
/// with the profile its certificate verified under, if it presented one.
fn dialback(profile: Option<TrustProfileKind>) -> PrincipalEvidence {
    PrincipalEvidence::Stream(StreamEvidence::for_test(
        AuthenticationStrength::Dialback,
        profile,
    ))
}

fn public_pkix() -> PrincipalEvidence {
    pkix(TrustProfileKind::PublicWebPki)
}

/// Every way a request can reach a decision that is not a trusted home's
/// `pkix` stream on the public profile. A `pkix` strength without the trust
/// profile its certificate verified under is not `pkix` evidence either.
fn weaker_evidence() -> [PrincipalEvidence; 5] {
    [
        PrincipalEvidence::NoStream,
        dialback(None),
        dialback(Some(TrustProfileKind::PublicWebPki)),
        dialback(Some(TrustProfileKind::PrivateCa)),
        PrincipalEvidence::Stream(StreamEvidence::for_test(AuthenticationStrength::Pkix, None)),
    ]
}

/// Whether `account`, reaching the decision with `evidence`, may perform
/// `action` in the fixture's room under `principals`.
async fn admitted(
    fixture: &GrantFixture,
    principals: &PrincipalPolicy,
    account: &str,
    evidence: PrincipalEvidence,
    action: HostGrantAction,
) -> bool {
    fixture
        .store
        .candidate_admission_as(
            &fixture.scope.room,
            &subject(account),
            &evidence,
            action,
            principals,
        )
        .await
        .expect("candidate admission")
        .admitted
}

/// Assert that `account` is admitted to exactly what `honoured` allows.
async fn assert_honoured_as(
    fixture: &GrantFixture,
    principals: &PrincipalPolicy,
    account: &str,
    evidence: PrincipalEvidence,
    honoured: RoomAffiliation,
) {
    for action in HostGrantAction::ALL {
        assert_eq!(
            admitted(fixture, principals, account, evidence, action).await,
            affiliation_allows(honoured, action),
            "{account} {evidence:?} {action:?}"
        );
    }
}

/// Record `affiliation` for `account` through the canonical path under
/// `policy` and activate it.
async fn grant(
    fixture: &GrantFixture,
    account: &str,
    affiliation: RoomAffiliation,
    policy: &IssuancePolicy,
) {
    let command = fixture.command(OWNER, account, affiliation).await;
    fixture
        .store
        .set_affiliation(&command, policy)
        .await
        .expect("grant recorded");
    assert_eq!(
        fixture.activate_current(&fixture.scope).await,
        Activation::Activated
    );
    assert_eq!(
        fixture.affiliations(account).await,
        Some((affiliation, affiliation))
    );
}

/// Record a member grant for `account` and then raise it to `affiliation`
/// in the store directly, as an older binary or an operator tool could,
/// bypassing issuance.
async fn store_outside_the_canonical_path(
    fixture: &GrantFixture,
    account: &str,
    affiliation: RoomAffiliation,
) {
    grant(
        fixture,
        account,
        RoomAffiliation::Member,
        &issuance_policy(&[]),
    )
    .await;
    fixture
        .ingress
        .execute(
            "UPDATE host_grants SET affiliation = ?, effective_affiliation = ? \
             WHERE lifecycle_id = ? AND room_jid = ? AND subject_jid = ?",
            waddle_server::db_params![
                affiliation.as_storage(),
                affiliation.as_storage(),
                fixture.scope.lifecycle.to_storage(),
                fixture.scope.room.as_str(),
                account
            ],
        )
        .await;
    assert_eq!(
        fixture.affiliations(account).await,
        Some((affiliation, affiliation))
    );
}

#[tokio::test]
async fn issuance_takes_its_trusted_homes_from_the_snapshot() {
    let services = [domain("muc.example.com"), domain("spaces.example.com")];
    let trusting = Snapshot::trusting().principals().await;
    let policy =
        IssuancePolicy::for_principals(&trusting, services.clone()).expect("issuance policy");
    assert_eq!(policy.principals(), &trusting);
    assert_eq!(policy.served_account_domains(), &served());
    assert_eq!(
        policy.check(&subject(TRUSTED_ADMIN), RoomAffiliation::Admin),
        Ok(IssuanceBasis::TrustedHome)
    );
    assert_eq!(
        policy.check(&subject(REMOTE_MEMBER), RoomAffiliation::Admin),
        Err(IssuanceRefusal::UntrustedHome)
    );
    // Entries match exactly: a subdomain of a trusted home is not one.
    assert_eq!(
        policy.check(&subject(SUBDOMAIN_ADMIN), RoomAffiliation::Owner),
        Err(IssuanceRefusal::UntrustedHome)
    );
    assert!(policy.admits_privileged_subject(&bare(TRUSTED_ADMIN)));
    assert!(!policy.admits_privileged_subject(&bare(REMOTE_MEMBER)));
    assert_eq!(
        policy.check(&subject(REMOTE_MEMBER), RoomAffiliation::Member),
        Ok(IssuanceBasis::Unprivileged)
    );

    // While S2S is off no trusted home is listed.
    let local = IssuancePolicy::for_principals(&PrincipalPolicy::local(served()), services.clone())
        .expect("issuance policy");
    assert_eq!(
        local.check(&subject(TRUSTED_ADMIN), RoomAffiliation::Admin),
        Err(IssuanceRefusal::UntrustedHome)
    );

    // A trusted home that is one of this deployment's service domains, which
    // the S2S loader does not know, is refused.
    let upload = Snapshot {
        allow: vec!["upload.example.com"],
        trusted_homes: vec!["upload.example.com"],
        ..Snapshot::trusting()
    }
    .principals()
    .await;
    assert_eq!(
        IssuancePolicy::for_principals(&upload, [domain("upload.example.com")]).err(),
        Some(IssuanceRefusal::TrustedHomeIsLocal)
    );
}

#[tokio::test]
async fn subdomains_and_served_accounts_on_streams_are_not_trusted_homes() {
    let trusting = Snapshot::trusting().principals().await;
    // A subdomain of a trusted home, admitted on its own: not a trusted home.
    let subdomain = trusting.witness(&bare(SUBDOMAIN_ADMIN), &public_pkix());
    let remote = subdomain.remote().expect("remote");
    assert_eq!(remote.admission(), Ok(()));
    assert!(!remote.trusted_home_listed());
    assert!(!remote.privilege_honoured());
    assert_eq!(
        subdomain.honour(RoomAffiliation::Admin),
        RoomAffiliation::None
    );
    assert_eq!(
        subdomain.honour(RoomAffiliation::Member),
        RoomAffiliation::Member
    );

    // A stream never carries an account of a served domain: such a request
    // is refused rather than decided as local.
    let claimed = trusting.witness(&bare(OWNER), &public_pkix());
    assert_eq!(
        claimed.remote().map(|remote| remote.admission()),
        Some(Err(RemoteRefusal::ServedDomainOnStream))
    );
    for affiliation in RoomAffiliation::ALL {
        let expected = if affiliation == RoomAffiliation::Outcast {
            RoomAffiliation::Outcast
        } else {
            RoomAffiliation::None
        };
        assert_eq!(claimed.honour(affiliation), expected);
    }

    // The local path: a served account without a stream is honoured as
    // stored, under every snapshot.
    for principals in [
        trusting.clone(),
        PrincipalPolicy::local(served()),
        Snapshot {
            require_pkix: true,
            ..Snapshot::trusting()
        }
        .principals()
        .await,
    ] {
        let local = principals.witness(&bare(OWNER), &PrincipalEvidence::NoStream);
        assert_eq!(local, PrincipalWitness::Served);
        for affiliation in RoomAffiliation::ALL {
            assert_eq!(local.honour(affiliation), affiliation);
        }
    }
    // A ban of a remote principal is honoured whatever else holds.
    for evidence in weaker_evidence() {
        assert_eq!(
            trusting
                .witness(&bare(TRUSTED_ADMIN), &evidence)
                .honour(RoomAffiliation::Outcast),
            RoomAffiliation::Outcast
        );
    }
}

/// A permission actor on the disposable SpiceDB, emptied and started as a
/// server starts it, guarding `store`'s scopes.
async fn live_permission_actor(store: &HostGrantStore) -> kameo::actor::ActorRef<PermissionActor> {
    let (endpoint, preshared_key) = live_spicedb::disposable_spicedb_env();
    let raw = prescience::Client::builder(&endpoint, &preshared_key)
        .insecure(true)
        .build()
        .await
        .expect("raw SpiceDB client");
    live_spicedb::empty_disposable_store(&raw).await;
    let mut config = ServerConfig::test_homeserver();
    config.spicedb = Some(SpiceDbConfig {
        endpoint,
        preshared_key,
        insecure: true,
    });
    let backend = PermissionActor::from_server_config(&config)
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
    live_spicedb::mark_test_store(&raw).await;
    actor
}

/// The journal's record of `account`'s change in the fixture's room from
/// `previous` to `affiliation` by an operation without an initiator, if it
/// holds one.
async fn change_without_initiator(
    fixture: &GrantFixture,
    account: &str,
    previous: RoomAffiliation,
    affiliation: RoomAffiliation,
) -> i64 {
    let conn = fixture.ingress.db.guard().await.expect("database guard");
    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM host_grant_operation_changes c \
             JOIN host_grant_operations o ON o.operation_id = c.operation_id \
             WHERE c.room_jid = ? AND c.subject_jid = ? AND c.previous_affiliation = ? \
             AND c.affiliation = ? AND o.kind = 'set_affiliation' AND o.initiator_jid IS NULL",
            waddle_server::db_params![
                fixture.scope.room.as_str(),
                account,
                previous.as_storage(),
                affiliation.as_storage()
            ],
        )
        .await
        .expect("journal query");
    rows.next()
        .await
        .expect("journal row")
        .expect("count row")
        .get(0)
        .expect("count")
}

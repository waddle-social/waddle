//! The host-grant model (ADR-0020 D5): issuance policy and which grants a
//! principal's witness honours. These cases need no database.
#![cfg(feature = "test-support")]

// The shared host-grant fixtures serve several suites; this one uses a subset.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;

use host_grant_support::{bare, issuance_policy, served, OWNER};
use waddle_server::permissions::host_grant::{
    IssuancePolicy, IssuanceRefusal, PrincipalEvidence, PrincipalPolicy, PrincipalWitness,
    RemoteRefusal, RoomAffiliation, ServedAccountDomains, SubjectHome,
};
use waddle_xmpp::identity::CanonicalDomain;

const CAROL: &str = "carol@example.com";

#[test]
fn issuance_admits_privileged_standing_for_local_and_trusted_accounts_only() {
    let policy = issuance_policy(&["trusted.example"]);
    assert!(policy.admits_privileged_subject(&bare(CAROL)));
    assert!(policy.admits_privileged_subject(&bare("admin@trusted.example")));
    assert!(!policy.admits_privileged_subject(&bare("mallory@remote.example")));
    // Trusted-home entries match exactly: a subdomain is another home.
    assert!(!policy.admits_privileged_subject(&bare("admin@sub.trusted.example")));

    let domain = |name: &str| CanonicalDomain::parse_exact(name).expect("canonical domain");
    assert_eq!(
        IssuancePolicy::new([domain("example.com")], [], [domain("example.com")]).err(),
        Some(IssuanceRefusal::TrustedHomeIsLocal)
    );
    for home in ["localhost", "192.0.2.1"] {
        assert_eq!(
            IssuancePolicy::new([domain("example.com")], [], [domain(home)]).err(),
            Some(IssuanceRefusal::InvalidTrustedHome),
            "{home}"
        );
    }
}

#[test]
fn with_s2s_off_only_a_served_account_s_grants_are_honoured() {
    // A replica that runs no S2S snapshot admits no remote domain, so a
    // remote account's grant contributes nothing, member-level grants
    // included; a ban is still a ban. A served account's grants are
    // honoured as stored.
    let principals = PrincipalPolicy::local(served());
    let local = principals.witness(&bare(OWNER), &PrincipalEvidence::NoStream);
    assert_eq!(local, PrincipalWitness::Served);
    for affiliation in RoomAffiliation::ALL {
        assert_eq!(local.honour(affiliation), affiliation);
        for remote in ["owner@sub.example.com", "owner@trusted.example"] {
            let witness = principals.witness(&bare(remote), &PrincipalEvidence::NoStream);
            assert_eq!(
                witness.remote().map(|witness| witness.admission()),
                Some(Err(RemoteRefusal::S2sDisabled)),
                "{remote}"
            );
            let expected = if affiliation == RoomAffiliation::Outcast {
                RoomAffiliation::Outcast
            } else {
                RoomAffiliation::None
            };
            assert_eq!(witness.honour(affiliation), expected);
        }
    }
    let served = ServedAccountDomains::new([
        CanonicalDomain::parse_exact("example.com").expect("canonical domain")
    ]);
    assert_eq!(served.home_of(&bare(OWNER)), SubjectHome::Served);
    // Domains match exactly: neither a subdomain nor a parent is served.
    for remote in [
        "owner@sub.example.com",
        "owner@com",
        "owner@trusted.example",
    ] {
        assert_eq!(
            served.home_of(&bare(remote)),
            SubjectHome::Remote,
            "{remote}"
        );
    }
    assert_eq!(
        ServedAccountDomains::default().home_of(&bare(OWNER)),
        SubjectHome::Remote
    );
}

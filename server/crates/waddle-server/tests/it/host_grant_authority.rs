//! The host-grant model (ADR-0020 D5): grant subjects, issuance policy and
//! the actions each affiliation holds. These cases need no database.
#![cfg(feature = "test-support")]

// The shared host-grant fixtures serve several suites; this one uses a subset.
#[allow(dead_code)]
#[path = "host_grant_support/mod.rs"]
mod host_grant_support;

use host_grant_support::{bare, issuance_policy, served, OWNER};
use jid::Jid;
use waddle_server::permissions::host_grant::{
    affiliation_allows, grant_allows, honoured_affiliation, GrantSubject, GrantSubjectError,
    HostGrantAction, IssuancePolicy, IssuanceRefusal, PrincipalEvidence, PrincipalPolicy,
    PrincipalWitness, RemoteRefusal, RoomAffiliation, ServedAccountDomains, SubjectHome,
};
use waddle_xmpp::identity::CanonicalDomain;

const CAROL: &str = "carol@example.com";

#[test]
fn a_grant_subject_is_a_canonical_bare_account_jid() {
    let full: Jid = "carol@example.com/phone".parse().expect("full JID");
    assert_eq!(
        GrantSubject::from_jid(&full),
        Err(GrantSubjectError::FullJid)
    );
    let service: Jid = "muc.example.com".parse().expect("service JID");
    assert_eq!(
        GrantSubject::from_jid(&service),
        Err(GrantSubjectError::ServiceIdentity)
    );
    assert_eq!(
        GrantSubject::new(bare("muc.example.com")),
        Err(GrantSubjectError::ServiceIdentity)
    );
    // The parser keeps a trailing dot; the identity profile's canonical form
    // has none, and the grant key is the canonical text.
    assert_eq!(
        GrantSubject::new(bare("carol@example.com.")),
        Err(GrantSubjectError::NotCanonical)
    );
    let account: Jid = CAROL.parse().expect("account JID");
    let accepted = GrantSubject::from_jid(&account).expect("canonical bare account JID");
    assert_eq!(accepted.as_str(), CAROL);
    assert_eq!(accepted.jid(), &bare(CAROL));
}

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
fn outcast_and_unaffiliated_subjects_hold_no_action_in_the_policy() {
    use HostGrantAction::{
        Delete, DeleteOwnMessage, EditOwnMessage, Manage, Moderate, Read, SendMessage, View,
    };
    for action in HostGrantAction::ALL {
        assert!(!affiliation_allows(RoomAffiliation::Outcast, action));
        assert!(!affiliation_allows(RoomAffiliation::None, action));
        // No explicit affiliation deletes a channel.
        assert_eq!(
            affiliation_allows(RoomAffiliation::Owner, action),
            action != Delete
        );
        assert_eq!(
            affiliation_allows(RoomAffiliation::Admin, action),
            action != Delete
        );
        assert_eq!(
            affiliation_allows(RoomAffiliation::Member, action),
            matches!(
                action,
                View | Read | SendMessage | EditOwnMessage | DeleteOwnMessage
            )
        );
    }
    assert!(!affiliation_allows(RoomAffiliation::Member, Moderate));
    assert!(!affiliation_allows(RoomAffiliation::Member, Manage));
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
        assert_eq!(honoured_affiliation(affiliation, &local), affiliation);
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
            assert_eq!(honoured_affiliation(affiliation, &witness), expected);
            for action in HostGrantAction::ALL {
                assert!(
                    !grant_allows(affiliation, affiliation, &witness, action),
                    "{remote} {affiliation:?} {action:?}"
                );
            }
        }
        // A recorded ban denies whatever the effective column says.
        for action in HostGrantAction::ALL {
            assert_eq!(
                grant_allows(affiliation, affiliation, &local, action),
                affiliation != RoomAffiliation::Outcast && affiliation_allows(affiliation, action),
                "{affiliation:?} {action:?}"
            );
            assert!(!grant_allows(
                RoomAffiliation::Outcast,
                affiliation,
                &local,
                action
            ));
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

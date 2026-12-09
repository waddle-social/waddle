//! A managed room's canonical grants, as the surfaces that do not seal a
//! room manifest decide from them.
//!
//! No scope is enrolled, so no room is managed and nothing reads these.

use std::collections::BTreeMap;

use jid::BareJid;

use super::model::{GrantGeneration, RoomAffiliation, ScopeLifecycleId};
use super::policy::{grant_allows, honoured_affiliation, HostGrantAction};
use super::principal::{PrincipalEvidence, PrincipalPolicy};

/// The canonical grants of one managed room, as one snapshot read them.
#[derive(Clone, Debug)]
pub struct RoomGrants {
    pub lifecycle: ScopeLifecycleId,
    /// The scope generation the snapshot saw.
    pub generation: GrantGeneration,
    pub room: BareJid,
    /// Whether the scope admits anything: it is active under the current
    /// authority incarnation and policy version.
    pub scope_admits: bool,
    /// Recorded and effective affiliation by subject.
    grants: BTreeMap<String, (RoomAffiliation, RoomAffiliation)>,
}

impl RoomGrants {
    /// Whether `subject`, reaching the decision with `evidence`, may perform
    /// `action`, decided by the admission policy (`policy::grant_allows`)
    /// with the grants `principals` honours.
    pub fn allows(
        &self,
        subject: &BareJid,
        evidence: &PrincipalEvidence,
        action: HostGrantAction,
        principals: &PrincipalPolicy,
    ) -> bool {
        self.scope_admits
            && self
                .grants
                .get(subject.as_str())
                .is_some_and(|(recorded, effective)| {
                    let witness = principals.witness(subject, evidence);
                    grant_allows(*recorded, *effective, &witness, action)
                })
    }

    /// The standing `subject`, reaching the decision with `evidence`, is
    /// honoured with: `Outcast` when its recorded or effective affiliation
    /// is outcast; otherwise its effective affiliation as admission honours
    /// it, or `None` when it holds no grant, the grant is not honoured or
    /// the scope admits nothing.
    pub fn standing(
        &self,
        subject: &BareJid,
        evidence: &PrincipalEvidence,
        principals: &PrincipalPolicy,
    ) -> RoomAffiliation {
        match self.grants.get(subject.as_str()) {
            None => RoomAffiliation::None,
            Some((RoomAffiliation::Outcast, _) | (_, RoomAffiliation::Outcast)) => {
                RoomAffiliation::Outcast
            }
            Some((_, effective)) if self.scope_admits => {
                honoured_affiliation(*effective, &principals.witness(subject, evidence))
            }
            Some(_) => RoomAffiliation::None,
        }
    }

    /// The subjects whose grants allow `action`, in canonical order. Each
    /// is decided without stream evidence: a listed subject is named, not
    /// requesting.
    pub fn admitted(&self, action: HostGrantAction, principals: &PrincipalPolicy) -> Vec<BareJid> {
        self.subjects()
            .filter(|subject| {
                self.allows(subject, &PrincipalEvidence::NoStream, action, principals)
            })
            .collect()
    }

    /// The affiliation recorded for `subject`: what the room's
    /// administration last set, whether or not it is effective yet.
    pub fn recorded_affiliation(&self, subject: &BareJid) -> RoomAffiliation {
        self.grants
            .get(subject.as_str())
            .map_or(RoomAffiliation::None, |(recorded, _)| *recorded)
    }

    /// The affiliation in effect for `subject`: the one admission honours.
    /// A recorded increase that is not yet effective does not show here.
    pub fn effective_affiliation(&self, subject: &BareJid) -> RoomAffiliation {
        self.grants
            .get(subject.as_str())
            .map_or(RoomAffiliation::None, |(_, effective)| *effective)
    }

    /// The subjects whose recorded affiliation is `affiliation`, in
    /// canonical order. A recorded increase that is not yet effective is
    /// listed; this is the room's list as administered, not as admitted.
    pub fn recorded(&self, affiliation: RoomAffiliation) -> Vec<BareJid> {
        self.subjects()
            .filter(|subject| {
                self.grants
                    .get(subject.as_str())
                    .is_some_and(|(recorded, _)| *recorded == affiliation)
            })
            .collect()
    }

    fn subjects(&self) -> impl Iterator<Item = BareJid> + '_ {
        self.grants
            .keys()
            .filter_map(|subject| subject.parse::<BareJid>().ok())
    }
}

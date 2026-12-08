//! Durable authority asserted for each ingress producer.
use crate::ingress_uow::IngressUowError;
use crate::ingress_uow::IngressUowTransaction;
use crate::ingress_uow::RoomPublication;
use crate::permissions::host_grant::{PrincipalEvidence, StreamEvidence};
use jid::BareJid;
use waddle_xmpp::auth::{AuthenticatedPrincipalRef, ExtensionGrantRef};

#[derive(Clone, Debug)]
pub struct ExtensionPrincipal {
    pub grant: ExtensionGrantRef,
    pub requester: Option<BareJid>,
    /// Effective sender: the requester for direct sends, the plugin actor for rooms.
    pub sender: BareJid,
}

/// An account at a domain this deployment does not serve, whose stanza an
/// inbound S2S stream carried to a local room, as an occupant (ADR-0020
/// D10), or to a local account, as the sender of a direct message (D7).
///
/// It names the account and what its stream proved, and nothing else: no
/// session, credential or grant. Whether its domain is admitted, and what
/// its grants are honoured as, is checked in the acceptance transaction
/// against the S2S snapshot the replica ran when it built the submission.
#[derive(Clone, Debug)]
pub struct RemoteOccupantPrincipal {
    pub account: BareJid,
    pub evidence: StreamEvidence,
}

#[derive(Clone, Debug)]
pub enum IngressPrincipal {
    RoomResult(Box<RoomPublication>),
    Authenticated(AuthenticatedPrincipalRef),
    Extension(ExtensionPrincipal),
    Remote(RemoteOccupantPrincipal),
}

impl IngressPrincipal {
    pub fn bare_jid(&self) -> &BareJid {
        match self {
            Self::RoomResult(result) => &result.source.room,
            Self::Authenticated(principal) => principal.bare_jid(),
            Self::Extension(principal) => &principal.sender,
            Self::Remote(principal) => &principal.account,
        }
    }

    /// How the principal's stanza reached the acceptance: on an inbound S2S
    /// stream for a remote occupant, and without one for every producer of
    /// this deployment (a local session, an extension, a room's own
    /// result).
    pub fn evidence(&self) -> PrincipalEvidence {
        match self {
            Self::Remote(principal) => PrincipalEvidence::Stream(principal.evidence),
            Self::RoomResult(_) | Self::Authenticated(_) | Self::Extension(_) => {
                PrincipalEvidence::NoStream
            }
        }
    }
}

/// What the admission of a submission must read from the transaction,
/// decided from the submission alone.
enum Admission<'a> {
    /// A live session of the authenticated principal.
    Session(&'a AuthenticatedPrincipalRef),
    /// The exact durable grant and, when it names one, the requester's account.
    Grant {
        grant: &'a ExtensionGrantRef,
        requester: Option<&'a BareJid>,
    },
    /// A room's own result: durable authority is checked later, in
    /// `apply_durable`, after the room and sequence locks.
    RoomResult,
    /// A remote occupant of a local room: the host-grant gate decides.
    RemoteRoom(&'a RemoteOccupantPrincipal),
    /// A remote sender's direct message to a local account.
    RemoteDirect {
        principal: &'a RemoteOccupantPrincipal,
        admission: &'a crate::permissions::host_grant::PrincipalPolicy,
    },
}

fn plan_admission(
    submission: &super::submission::IngressSubmission,
) -> Result<Admission<'_>, IngressUowError> {
    use super::identity::{IngressStreamIdentity, RemoteIngressTarget};
    use crate::server::routes::interpret::effects::RoomExecutionPath;
    use waddle_xmpp::ingress::{NormalizedTarget, TransportGeneration};
    match (
        &submission.principal,
        &submission.identity,
        submission.connection_generation,
    ) {
        (
            IngressPrincipal::Authenticated(principal),
            identity,
            TransportGeneration::Connection(_),
        ) => {
            session_identity_admits(identity, principal)?;
            Ok(Admission::Session(principal))
        }
        (
            IngressPrincipal::Extension(principal),
            IngressStreamIdentity::Extension { plugin, requester },
            TransportGeneration::Host,
        ) => {
            if plugin != &principal.grant.plugin
                || requester != &principal.requester
                || !provider_room_admits(&principal.grant.scope, &submission.target)
            {
                return Err(IngressUowError::PrincipalAssertionFailed);
            }
            Ok(Admission::Grant {
                grant: &principal.grant,
                requester: principal.requester.as_ref(),
            })
        }
        (
            IngressPrincipal::RoomResult(result),
            IngressStreamIdentity::RoomResult { id, room },
            TransportGeneration::Host,
        ) if id == &result.id
            && room == &result.source.room
            && result.subscription.room == *room
            && submission.sender.to_bare() == *room
            && submission.target == NormalizedTarget::Bare(room.clone()) =>
        {
            Ok(Admission::RoomResult)
        }
        (
            IngressPrincipal::Remote(principal),
            IngressStreamIdentity::Remote {
                account,
                target: RemoteIngressTarget::Room,
            },
            TransportGeneration::Host,
        ) if account == &principal.account
            && submission.sender.to_bare() == principal.account
            && matches!(&submission.target, NormalizedTarget::Bare(_)) =>
        {
            Ok(Admission::RemoteRoom(principal))
        }
        (
            IngressPrincipal::Remote(principal),
            IngressStreamIdentity::Remote {
                account,
                target: RemoteIngressTarget::Account { admission },
            },
            TransportGeneration::Host,
        ) if account == &principal.account
            && submission.sender.to_bare() == principal.account
            && matches!(submission.plan.room_execution, RoomExecutionPath::None) =>
        {
            Ok(Admission::RemoteDirect {
                principal,
                admission,
            })
        }
        _ => Err(IngressUowError::PrincipalAssertionFailed),
    }
}

/// A connection principal is admitted by every identity but another
/// principal's ephemeral stream and the host-only identities.
fn session_identity_admits(
    identity: &super::identity::IngressStreamIdentity,
    principal: &AuthenticatedPrincipalRef,
) -> Result<(), IngressUowError> {
    use super::identity::IngressStreamIdentity;
    match identity {
        IngressStreamIdentity::Ephemeral {
            principal: expected,
        } if principal != expected => Err(IngressUowError::PrincipalAssertionFailed),
        IngressStreamIdentity::Extension { .. }
        | IngressStreamIdentity::RoomResult { .. }
        | IngressStreamIdentity::Remote { .. } => Err(IngressUowError::PrincipalAssertionFailed),
        IngressStreamIdentity::Resumable { .. }
        | IngressStreamIdentity::Ephemeral { .. }
        | IngressStreamIdentity::Relayed { .. } => Ok(()),
    }
}

/// A provider-room grant admits only a stanza addressed to its room.
fn provider_room_admits(
    scope: &waddle_xmpp::auth::ExtensionGrantScope,
    target: &waddle_xmpp::ingress::NormalizedTarget,
) -> bool {
    use waddle_xmpp::auth::ExtensionGrantScope;
    use waddle_xmpp::ingress::NormalizedTarget;
    let ExtensionGrantScope::ProviderRoom(room) = scope else {
        return true;
    };
    match target {
        NormalizedTarget::Absent => false,
        NormalizedTarget::Bare(target) => target == room,
        NormalizedTarget::Full(target) => target.to_bare() == *room,
    }
}

fn session_admitted(
    assertion: crate::ingress_uow::PrincipalAssertion,
) -> Result<(), IngressUowError> {
    match assertion {
        crate::ingress_uow::PrincipalAssertion::Asserted => Ok(()),
        crate::ingress_uow::PrincipalAssertion::PrincipalAssertionFailed => {
            Err(IngressUowError::PrincipalAssertionFailed)
        }
    }
}

/// The D1 decision at the effect boundary: a domain the snapshot this
/// replica runs does not admit commits nothing, whatever admitted its stream
/// or its seat earlier. A managed room decides the rest from its grants; any
/// other room keeps its own checks.
fn host_gate_admits(
    attachment: Option<crate::permissions::host_grant::HostGrantAttachment>,
    principal: &RemoteOccupantPrincipal,
) -> Result<(), IngressUowError> {
    if let Some(attachment) = attachment {
        let witness = attachment.principals().witness(
            &principal.account,
            &PrincipalEvidence::Stream(principal.evidence),
        );
        if !witness.grants_honoured() {
            return Err(IngressUowError::PrincipalAssertionFailed);
        }
    }
    Ok(())
}

/// The acceptance of a remote sender's direct message to a local account
/// (ADR-0020 D7; gate G18), checked in the acceptance transaction:
///
/// - D1 at the effect: the sender's domain is admitted under `admission`,
///   the S2S policy of the replica that built the submission. The snapshot
///   is the one captured then, before the commit, not one read in the
///   transaction: a domain the snapshot no longer admitted commits nothing,
///   whatever admitted its stream earlier, and one de-admitted by a
///   snapshot swapped in while the acceptance runs is refused from the
///   next stanza on.
/// - The recipient named by the target, bare or full, is an account of this
///   deployment, at a domain `admission` serves, and its JID is not
///   retired; these are read in the transaction
///   (`RemoteRecipientRepository`).
///
/// Every refusal is the same failed assertion, so the caller, which answers
/// a remote sender nothing whatever the outcome, cannot tell them apart
/// either. This is the part that reads nothing: it answers the recipient
/// whose account the transaction must then assert.
fn remote_direct_recipient(
    submission: &super::submission::IngressSubmission,
    principal: &RemoteOccupantPrincipal,
    admission: &crate::permissions::host_grant::PrincipalPolicy,
) -> Result<BareJid, IngressUowError> {
    use waddle_xmpp::ingress::NormalizedTarget;
    let witness = admission.witness(
        &principal.account,
        &PrincipalEvidence::Stream(principal.evidence),
    );
    if !witness
        .remote()
        .is_some_and(|remote| remote.admission().is_ok())
    {
        return Err(IngressUowError::PrincipalAssertionFailed);
    }
    let recipient = match &submission.target {
        NormalizedTarget::Bare(recipient) => recipient.clone(),
        NormalizedTarget::Full(recipient) => recipient.to_bare(),
        NormalizedTarget::Absent => return Err(IngressUowError::PrincipalAssertionFailed),
    };
    if recipient.node().is_none() || recipient == principal.account {
        return Err(IngressUowError::PrincipalAssertionFailed);
    }
    Ok(recipient)
}

fn recipient_admitted(
    assertion: crate::ingress_uow::RecipientAssertion,
) -> Result<(), IngressUowError> {
    match assertion {
        crate::ingress_uow::RecipientAssertion::Asserted => Ok(()),
        crate::ingress_uow::RecipientAssertion::Unknown => {
            Err(IngressUowError::PrincipalAssertionFailed)
        }
    }
}

pub(crate) async fn assert_admission(
    tx: &mut IngressUowTransaction<'_>,
    submission: &super::submission::IngressSubmission,
) -> Result<(), IngressUowError> {
    use crate::ingress_uow::{
        ExtensionGrantRepository, PrincipalRepository, RemoteRecipientRepository,
    };
    match plan_admission(submission)? {
        Admission::Session(principal) => {
            session_admitted(PrincipalRepository::assert_principal(tx, principal).await?)
        }
        Admission::Grant { grant, requester } => {
            ExtensionGrantRepository::assert_grant(tx, grant).await?;
            if let Some(requester) = requester {
                ExtensionGrantRepository::assert_requester(tx, requester).await?;
            }
            Ok(())
        }
        Admission::RoomResult => Ok(()),
        Admission::RemoteRoom(principal) => host_gate_admits(tx.host_grant_attachment(), principal),
        Admission::RemoteDirect {
            principal,
            admission,
        } => {
            let recipient = remote_direct_recipient(submission, principal, admission)?;
            recipient_admitted(
                RemoteRecipientRepository::assert_recipient(tx, &recipient, admission.served())
                    .await?,
            )
        }
    }
}

/// [`assert_admission`] inside a synchronous write closure: the same
/// decisions and the same reads in the same order, with the host-grant gate
/// read at the same point of the transaction. Called only by the equivalence
/// suite until the commit transaction runs as one closure.
#[cfg(feature = "test-support")]
pub(crate) fn assert_admission_in_write(
    write: &mut crate::ingress_uow::IngressWrite<'_, '_, '_>,
    submission: &super::submission::IngressSubmission,
) -> Result<(), IngressUowError> {
    use crate::ingress_uow::{
        ExtensionGrantRepository, PrincipalRepository, RemoteRecipientRepository,
    };
    match plan_admission(submission)? {
        Admission::Session(principal) => session_admitted(
            PrincipalRepository::assert_principal_in_write(write.transaction_mut(), principal)?,
        ),
        Admission::Grant { grant, requester } => {
            ExtensionGrantRepository::assert_grant_in_write(write.transaction_mut(), grant)?;
            if let Some(requester) = requester {
                ExtensionGrantRepository::assert_requester_in_write(
                    write.transaction_mut(),
                    requester,
                )?;
            }
            Ok(())
        }
        Admission::RoomResult => Ok(()),
        Admission::RemoteRoom(principal) => {
            host_gate_admits(write.host_grant_attachment(), principal)
        }
        Admission::RemoteDirect {
            principal,
            admission,
        } => {
            let recipient = remote_direct_recipient(submission, principal, admission)?;
            recipient_admitted(RemoteRecipientRepository::assert_recipient_in_write(
                write.transaction_mut(),
                &recipient,
                admission.served(),
            )?)
        }
    }
}

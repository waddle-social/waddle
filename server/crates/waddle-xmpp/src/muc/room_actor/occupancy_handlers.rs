use crate::metrics::MucOccupancyHandlerTimer;
use crate::muc::durable::AffiliationEntry;
use crate::muc::room::{MujiPresenceState, Occupant};
use crate::muc::RoomMutationEffects;
use crate::xep::xep0272::Muji;
use crate::xep::InCallPresenceState;
use std::convert::Infallible;

use jid::{BareJid, FullJid};
use kameo::message::Context;
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::presence::Presence;

use super::{
    affiliation_overflows_full_room, JoinDenialReason, JoinExistingOccupant, JoinOutcome,
    LeaveOutcome, OccupancyWatermark, PresenceUpdateOutcome, ProjectionGate, RoomActor,
    RoomActorError,
};
use crate::muc::durable::{
    ChannelId, OccupancyLeaveCause, RoomDurableMutation, RoomProjection, RoomProjectionKind,
    WaddleId,
};
use crate::muc::{MucRoom, RoomConfig, RoomPassword};
use crate::types::{Affiliation, Role};

/// The affiliation a join request carries into the room, typed by
/// where it came from (#1110/#1134).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinAffiliationGrant {
    /// The joiner brings no affiliation of their own; whatever the
    /// room's affiliation list already stores applies.
    Unaffiliated,
    /// Derived by the join-path authz resolver from the managed
    /// channel / space graph. Reconstructible on the next join, so it
    /// is stored with [`AffiliationProvenance::ResolverDerived`] and
    /// never blocks room dormancy.
    ///
    /// [`AffiliationProvenance::ResolverDerived`]: crate::muc::affiliation::AffiliationProvenance::ResolverDerived
    Resolver(Affiliation),
    /// XEP-0045 §10.1.1: this join created the room, so the joiner is
    /// the room creator and receives Owner. Stored as an explicit
    /// grant — it is not reconstructible from any resolver.
    CreatorOwner,
    /// A host-owned entity (an extension bot) holding a transient
    /// occupancy while it posts server-authored messages. Nothing is
    /// written to the affiliation list and the admission revision does
    /// not move, so the occupant is never a durable recipient and leaves
    /// nothing that blocks dormancy. It enters a members-only room unless outcast (never a
    /// group DM) and speaks as at least a Participant.
    HostOwned,
}

pub struct JoinWithAffiliation {
    pub sender_jid: FullJid,
    pub nick: String,
    pub affiliation_grant: JoinAffiliationGrant,
    pub local_domain: Box<str>,
    pub admission_revision: u64,
    pub session: OccupancySessionGeneration,
    /// Whether the joiner is an account of the tenant whose MUC service
    /// hosts the room, which decides the nick it is seated under (see
    /// [`join_nick`]).
    pub joiner_domain: JoinerDomain,
    /// Whether the join answers the room's password gate (XEP-0045 §7.2.1).
    pub password: Box<JoinPassword>,
}

/// The password a join presents to a password-protected room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinPassword {
    /// An occupant's own entry: the `<password/>` its presence carried, if
    /// any. A password-protected room admits it only when the password
    /// matches, whatever the occupant's affiliation (XEP-0045 §7.2.1 makes
    /// no exception).
    Presented(Option<RoomPassword>),
    /// The server seats the occupant on a decision it has already taken
    /// (a bot, an invitation, the re-seating of an occupant admitted
    /// earlier), so there is no joiner to challenge.
    NotChallenged,
}

/// Where a joiner's account lives relative to the room: the caller resolves
/// the tenant running the room's MUC service and compares its account
/// domain (`waddle.social` for `muc.waddle.social`) with the joiner's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinerDomain {
    /// An account of the room's own tenant.
    RoomTenant,
    /// An account of any other domain: a co-hosted tenant's or one on a
    /// remote server.
    Other,
    /// Not resolved by an internal caller; held to the requested nick as
    /// before, with no reserved nicks.
    Unresolved,
}

/// The nick a join requesting `requested` is seated under.
///
/// An account of the room's own tenant keeps the nick it asks for, which
/// another account holding it refuses with `<conflict/>`. Every other
/// account — a co-hosted tenant's or one on a remote server — is seated
/// under its bare JID whatever it asks for (XEP-0045 §7.2.9: the room
/// assigns the nick and says so with status 210), so accounts of
/// different domains never contend for a nick. A nick with `@` is
/// reserved for those: the room's own accounts asking for one are refused
/// with `<not-acceptable/>`.
pub(in crate::muc::room_actor) fn join_nick(
    requested: String,
    joiner: &BareJid,
    joiner_domain: JoinerDomain,
) -> Result<String, RoomActorError> {
    match joiner_domain {
        JoinerDomain::Other => Ok(joiner.to_string()),
        JoinerDomain::RoomTenant if requested.contains('@') => {
            Err(RoomActorError::NickReserved(requested))
        }
        JoinerDomain::RoomTenant | JoinerDomain::Unresolved => Ok(requested),
    }
}

/// Whether the decision a caller made before it sent a message still holds.
///
/// The room actor asks it in the turn that applies the message, before it
/// records anything. A caller whose authority lives outside the room (a
/// grant store the room only mirrors) decides before it asks the actor, and
/// the message then waits in the mailbox: the check lets a decision that was
/// overtaken meanwhile change nothing. It is synchronous and must not block.
#[derive(Clone)]
pub struct AdmissionCheck(std::sync::Arc<dyn Fn() -> bool + Send + Sync>);

impl AdmissionCheck {
    pub fn new(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(check))
    }

    /// Whether the caller's decision still holds, as of now.
    pub fn holds(&self) -> bool {
        (self.0)()
    }
}

impl std::fmt::Debug for AdmissionCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionCheck").finish_non_exhaustive()
    }
}

/// [`JoinWithAffiliation`] for a caller whose decision to admit the joiner
/// can be overtaken: the actor asks `admission` in the turn that seats the
/// occupant, before the join changes anything, and answers
/// [`RoomActorError::StaleAdmissionRevision`] when the decision no longer
/// holds, as it does for a join its own affiliation changes overtook.
pub struct JoinWithAffiliationIfAdmitted {
    pub join: JoinWithAffiliation,
    pub admission: AdmissionCheck,
}

impl kameo::message::Message<JoinWithAffiliationIfAdmitted> for RoomActor {
    type Reply = Result<JoinOutcome, RoomActorError>;

    async fn handle(
        &mut self,
        msg: JoinWithAffiliationIfAdmitted,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.join_with_affiliation(msg.join, Some(&msg.admission))
            .await
    }
}

impl kameo::message::Message<JoinWithAffiliation> for RoomActor {
    type Reply = Result<JoinOutcome, RoomActorError>;

    async fn handle(
        &mut self,
        msg: JoinWithAffiliation,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.join_with_affiliation(msg, None).await
    }
}

impl MucRoom {
    /// Check whether a device may enter with the room's current affiliation
    /// and password. This check does not seat it or reserve a nickname.
    pub async fn check_join_eligibility(
        &self,
        sender: &FullJid,
        grant: JoinAffiliationGrant,
        password: &JoinPassword,
    ) -> Result<(), JoinDenialReason> {
        let account = sender.to_bare();
        let admitted = match grant {
            JoinAffiliationGrant::HostOwned => {
                !self.config.group_dm && self.affiliation(&account) != Affiliation::Outcast
            }
            _ => self.can_user_join(&account),
        };
        if !admitted {
            return Err(if self.is_locked() {
                JoinDenialReason::Locked
            } else if self.affiliation(&account) == Affiliation::Outcast {
                JoinDenialReason::Banned
            } else {
                JoinDenialReason::MembersOnly
            });
        }
        // XEP-0045 §7.2.1: only an already seated device may re-enter a
        // password-protected room without presenting the password again.
        let Some(secret) = self.config.room_secret.clone() else {
            return Ok(());
        };
        let JoinPassword::Presented(presented) = password else {
            return Ok(());
        };
        if self.find_nick_by_real_jid(sender).is_some() {
            return Ok(());
        }
        let verified = match presented.clone() {
            Some(password) => tokio::task::spawn_blocking(move || secret.verify(&password))
                .await
                .unwrap_or(false),
            None => false,
        };
        if verified {
            Ok(())
        } else {
            Err(JoinDenialReason::PasswordRequired)
        }
    }
}

impl RoomActor {
    /// Seat a joiner. `admission`, when given, is asked before the join
    /// changes anything.
    async fn join_with_affiliation(
        &mut self,
        msg: JoinWithAffiliation,
        admission: Option<&AdmissionCheck>,
    ) -> Result<JoinOutcome, RoomActorError> {
        let reply: Result<JoinOutcome, RoomActorError> = async {
            let _handler_timer = MucOccupancyHandlerTimer::start("join");
            // #1108: a caller holding a stale ActorRef must retry through the
            // registry. For an inactivity seal this also re-checks ownership so
            // the seal can strengthen to OwnershipLost before the reaper runs.
            self.reject_sealed_join().await?;
            // ADR-0017 Phase 3 Slice 7 FIX 4 (council-adjudicated): refuse to
            // admit a join while this incarnation's durable restore is
            // unresolved (a genuine backend failure, not a legitimate brand
            // -new room) — see `RoomActor::ensure_restored_before_join`.
            self.ensure_restored_before_join().await?;
            self.gate_join_ownership().await?;
            if self.invite_rollback_pending(&msg.sender_jid.to_bare()) {
                return Err(RoomActorError::InviteRollbackPending);
            }
            let joining_bare_jid = msg.sender_jid.to_bare();
            if !self.admission_revision_is_current(&joining_bare_jid, msg.admission_revision) {
                return Err(RoomActorError::StaleAdmissionRevision);
            }
            // The caller's decision is asked before the join changes
            // anything, the affiliation it carries included: a decision
            // overtaken while the join waited in the mailbox seats nobody
            // and leaves the room's list as it is.
            if admission.is_some_and(|admission| !admission.holds()) {
                return Err(RoomActorError::StaleAdmissionRevision);
            }

            let mut resolver_join_advanced_admission_revision = false;
            match msg.affiliation_grant {
                JoinAffiliationGrant::Unaffiliated => {}
                JoinAffiliationGrant::Resolver(affiliation) => {
                    // Resolver-derived affiliations are reconstructible from the
                    // channel/space graph, so they intentionally remain memory-only.
                    // Applied unconditionally, including `Affiliation::None`:
                    // a resolver revocation must clear any stale
                    // resolver-derived Member/Admin entry so the revoked
                    // user no longer passes members-only admission below.
                    // `set_with_provenance` keeps this safe — it refuses
                    // resolver writes over explicit grants (bans survive)
                    // and removes the map entry on a None write.
                    //
                    // An applied change bumps the admission revision immediately
                    // (like `ChangeAffiliation`). If the resolver value is already
                    // identical, a successful admission bumps it below: a delayed
                    // `SyncResolverAffiliation` from an earlier rejected
                    // join of this user carries the pre-change revision and
                    // must be refused, or it would clear the affiliation
                    // this join just re-derived.
                    if self
                        .room
                        .update_affiliation_from_resolver(msg.sender_jid.to_bare(), affiliation)
                        .is_some()
                    {
                        self.invalidate_invite_grant(&msg.sender_jid.to_bare());
                        self.advance_member_admission_revision(&joining_bare_jid);
                        resolver_join_advanced_admission_revision = true;
                    }
                }
                JoinAffiliationGrant::CreatorOwner => {
                    // #1134 defense-in-depth on top of the registry's
                    // created-bit: XEP-0045 §10.1.1 gives Owner to the
                    // creator only, so the grant applies only while no
                    // owner exists. If two racing first-joins both claim
                    // creatorship, the actor's serialized mailbox makes
                    // exactly one of them the owner.
                    if !self.room.has_owner() {
                        self.commit_durable(
                            RoomDurableMutation::Affiliation(AffiliationEntry::new(
                                msg.sender_jid.to_bare(),
                                Some(Affiliation::Owner),
                            )),
                            RoomMutationEffects::none(),
                        )
                        .await
                        .map_err(|error| match error {
                            super::DurablePersistError::NotOwner
                            | super::DurablePersistError::CommitOutcomeUnknown => {
                                RoomActorError::RoomSealed
                            }
                            super::DurablePersistError::OwnershipUnavailable
                            | super::DurablePersistError::PersistFailed => {
                                RoomActorError::OwnershipUnavailable
                            }
                        })?;
                        self.room
                            .set_affiliation(msg.sender_jid.to_bare(), Affiliation::Owner);
                        self.invalidate_invite_grant(&msg.sender_jid.to_bare());
                    }
                }
                JoinAffiliationGrant::HostOwned => {}
            }

            self.room
                .check_join_eligibility(&msg.sender_jid, msg.affiliation_grant, &msg.password)
                .await
                .map_err(|reason| RoomActorError::JoinForbidden { reason })?;
            let mut msg = msg;
            msg.nick = join_nick(msg.nick, &joining_bare_jid, msg.joiner_domain)?;
            // #1107: the same FULL JID must never hold two occupancies.
            // Sibling sessions of the same BARE jid legitimately share one
            // nick (multi-session join below), but this exact session
            // joining under a second nick would create a ghost occupancy
            // that leave-cleanup misses. Nicknames are locked to identity,
            // so refuse per XEP-0045 §7.6 (`<not-acceptable/>`).
            if let Some(current_nick) = self.room.find_nick_by_real_jid(&msg.sender_jid) {
                if current_nick != msg.nick {
                    return Err(RoomActorError::OccupantAlreadyJoinedUnderDifferentNick {
                        current_nick: current_nick.to_owned(),
                        requested_nick: msg.nick,
                    });
                }
            }
            let mut is_same_bare_multi_session_join = false;
            let is_existing_session_rejoin = self
                .room
                .occupant_sessions(&msg.nick)
                .iter()
                .any(|session| session == &msg.sender_jid);
            if let Some(existing) = self.room.occupant(&msg.nick) {
                if existing.real_jid != msg.sender_jid {
                    if existing.real_jid.to_bare() == msg.sender_jid.to_bare() {
                        is_same_bare_multi_session_join = true;
                    } else {
                        return Err(RoomActorError::NickAlreadyInUse(msg.nick));
                    }
                }
            }
            let joining_affiliation = self.room.affiliation(&msg.sender_jid.to_bare());
            if self.room.is_full()
                && !is_existing_session_rejoin
                && !is_same_bare_multi_session_join
                && !affiliation_overflows_full_room(joining_affiliation)
            {
                return Err(RoomActorError::RoomFull);
            }

            // Filter displaced call state from the reply without changing live
            // state until the occupancy projection has committed.
            let displaces_session = self
                .room
                .session_generation(&msg.sender_jid)
                .is_some_and(|previous| previous != msg.session);
            let existing_occupants: Vec<JoinExistingOccupant> = self
                .room
                .occupants
                .values()
                .flat_map(|o| {
                    self.room.occupant_sessions(&o.nick).into_iter().map(|jid| {
                        let displaced = displaces_session && jid == msg.sender_jid;
                        let (muji, in_call) = if displaced {
                            Default::default()
                        } else if jid == msg.sender_jid {
                            // A session entering again sees its own marker
                            // also while the room holds it.
                            (
                                self.room.muji_for_session(&o.nick, &jid),
                                self.room.in_call_state_for_session(&o.nick, &jid),
                            )
                        } else {
                            (
                                self.room.shown_muji_for_session(&o.nick, &jid),
                                self.room.shown_in_call_state(&o.nick, &jid),
                            )
                        };
                        JoinExistingOccupant {
                            jid,
                            nick: o.nick.clone(),
                            affiliation: o.affiliation,
                            role: o.role,
                            muji,
                            in_call,
                        }
                    })
                })
                .collect();

            // Resolver cache updates deliberately precede this commit so a
            // revocation is visible to the admission checks even during outage.
            let Some(durable_nick) =
                crate::muc::durable::MucOccupantNick::try_new(msg.nick.clone())
            else {
                return Err(RoomActorError::NickAlreadyInUse(msg.nick));
            };
            // The session's occupancy order is minted BEFORE the durable commit
            // awaits: a disconnect cleanup racing a blocked projection (the WS
            // backstop cancelled the waiter, the actor kept running) mints its
            // leave attempt during this await, and that attempt must post-date
            // the join it targets — not be `Superseded` by an order assigned
            // when the projection finally applied (#1647, codex round 27).
            let join_order = next_occupancy_order();
            // A resumed session refreshing the seat it holds keeps that
            // occupancy and its identity. Every other join starts a new
            // occupancy, also when this connection held the seat before it
            // left, and takes an identity no earlier occupancy had.
            let refreshes_seat = self.room.session_generation(&msg.sender_jid) == Some(msg.session)
                && self.room.find_nick_by_real_jid(&msg.sender_jid) == Some(msg.nick.as_str());
            let seat = if refreshes_seat {
                self.room.session_seat(&msg.sender_jid)
            } else {
                Some(waddle_xmpp_core::OccupancySeatId::mint())
            };
            // The role is corrected by the report that follows the projection;
            // what must precede the commit is the seat itself.
            self.record_seat_before_join(
                &msg.sender_jid,
                &msg.nick,
                joining_affiliation,
                self.room.derive_role_from_affiliation(joining_affiliation),
                msg.session,
                seat,
            )
            .await?;
            let gate = self
                .commit_projection(RoomProjection::OccupancyJoin {
                    occupant: msg.sender_jid.clone(),
                    nick: durable_nick,
                    session: msg.session,
                })
                .await
                .map_err(Self::map_projection_commit_error)?;
            self.project(gate, RoomProjectionKind::OccupancyJoin, |actor| {
                let occupant_count_before = actor.room.occupant_count();
                if displaces_session {
                    actor
                        .room
                        .clear_session_call_state(&msg.nick, &msg.sender_jid);
                }
                // Refreshing a resumed seated session does not create a new
                // occupancy. Frozen delivery guards only change on replacement.
                let joined_at = (actor.room.session_generation(&msg.sender_jid)
                    == Some(msg.session)
                    && actor.room.find_nick_by_real_jid(&msg.sender_jid)
                        == Some(msg.nick.as_str()))
                .then(|| actor.room.session_watermark(&msg.sender_jid))
                .flatten()
                .unwrap_or_else(|| {
                    OccupancyWatermark::from_revision(actor.occupancy_revision.saturating_add(1))
                });
                let joined_jid = msg.sender_jid.clone();
                let new_occupant = actor.room.add_occupant_with_affiliation(
                    msg.sender_jid,
                    msg.nick.clone(),
                    Some(&*msg.local_domain),
                    joined_at,
                    msg.session,
                );
                // A host-owned sender is unaffiliated by design; in a moderated
                // room that alone would make it a voiceless Visitor.
                let new_occupant_role = match (msg.affiliation_grant, new_occupant.role) {
                    (JoinAffiliationGrant::HostOwned, Role::Visitor) => Role::Participant,
                    (_, role) => role,
                };
                let new_occupant_affiliation = new_occupant.affiliation;
                if let Some(occupant) = actor.room.occupants.get_mut(&msg.nick) {
                    occupant.role = new_occupant_role;
                }
                actor.room.set_session_order(&joined_jid, join_order);
                actor.room.set_session_generation(&joined_jid, msg.session);
                actor.room.set_session_seat(&joined_jid, seat);
                actor.note_session_joined(&joined_jid);
                let occupant_count = actor.room.occupant_count();
                crate::metrics::record_muc_presence("join");
                crate::metrics::adjust_muc_occupant_total(
                    occupant_count as i64 - occupant_count_before as i64,
                );
                let room_jid = actor.room.room_jid.clone();
                if matches!(msg.affiliation_grant, JoinAffiliationGrant::Resolver(_))
                    && !resolver_join_advanced_admission_revision
                {
                    actor.advance_member_admission_revision(&joining_bare_jid);
                }
                actor.occupancy_revision = actor.occupancy_revision.saturating_add(1);
                JoinOutcome {
                    existing_occupants,
                    new_occupant_affiliation,
                    new_occupant_role,
                    occupant_count,
                    room_jid,
                    is_same_bare_multi_session_join,
                    is_existing_session_rejoin,
                    subject_state: actor.room.subject.clone(),
                    nick: msg.nick,
                }
            })
            .map_err(Self::map_projection_refusal)
        }
        .await;
        self.report_occupancy().await;
        reply
    }
}

pub struct LeaveByRealJid {
    pub sender_jid: FullJid,
    pub cause: OccupancyLeaveCause,
    pub session: LeaveSessionSelector,
    /// Idempotency key of this logical departure. A caller whose reply timed
    /// out after the message was enqueued retries with the SAME id: if the
    /// actor already completed the departure it replays the retained
    /// [`LeaveOutcome`] (exactly once) instead of answering `NotOccupant`, so
    /// the departure's effects are never lost.
    pub attempt: LeaveAttemptId,
    /// Whether this ask is a retained retry of an earlier departure. Only a
    /// retry may consume the full JID's unacknowledged receipt by JID
    /// fallback (its own attempt may have been coalesced away); a fresh ask
    /// for a gone session is simply `NotOccupant`, so a receipt whose
    /// acknowledgement is still in flight can never be replayed by an
    /// unrelated later leave.
    pub origin: LeaveOrigin,
}

/// Provenance of a `LeaveByRealJid` ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveOrigin {
    /// A first attempt (explicit leave, disconnect cleanup, admin removal).
    Fresh,
    /// A retry of a retained departure responsibility (janitor).
    RetainedRetry,
}

/// Idempotency key for one logical `LeaveByRealJid` departure, minted from
/// the process-wide occupancy order so the actor can tell whether a session
/// existed when the attempt was first issued: a session that joined AFTER
/// the attempt was minted is never the attempt's target (`Superseded`),
/// which makes late retries safe against any number of rejoins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LeaveAttemptId(OccupancyOrder);

impl LeaveAttemptId {
    pub fn generate() -> Self {
        Self(next_occupancy_order())
    }

    /// Position of this attempt in the process-wide occupancy order.
    pub fn order(self) -> OccupancyOrder {
        self.0
    }
}

/// A position in the process-wide monotonic occupancy order shared by session
/// joins and leave attempts. Unlike the room's occupancy watermark it advances
/// on every join in every room (memory-only rooms included), so comparing two
/// positions always tells which event came first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OccupancyOrder(u64);

impl OccupancyOrder {
    #[cfg(test)]
    pub const fn from_raw(order: u64) -> Self {
        Self(order)
    }
}

static OCCUPANCY_ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Mint the next position in the process-wide occupancy order.
pub fn next_occupancy_order() -> OccupancyOrder {
    OccupancyOrder(OCCUPANCY_ORDER.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveSessionSelector {
    Any,
    Generation(OccupancySessionGeneration),
    JoinedAtOrBefore(OccupancyWatermark),
}

#[derive(Debug, kameo::Reply)]
pub enum LeaveDisposition {
    Left(Box<LeaveOutcome>),
    NotOccupant,
    /// The attempt is stale. Only a different current occupancy generation
    /// proves that media belonging to the requested generation is displaced.
    Superseded {
        current_generation: Option<OccupancySessionGeneration>,
    },
    Deferred {
        watermark: OccupancyWatermark,
    },
    /// The departure changed local state but must not emit leave effects.
    /// Store-less room with a destroy/dormancy in flight: the departure was
    /// recorded but nothing fans out. Carries the leaver's affiliation so the
    /// XEP-0045 §7.14 self-presence echo can report it.
    Suppressed {
        nick: crate::muc::MucOccupantNick,
        affiliation: Affiliation,
        /// The attempt to acknowledge (see [`super::LeaveOutcome::acknowledge`]).
        attempt: LeaveAttemptId,
    },
}

impl kameo::message::Message<LeaveByRealJid> for RoomActor {
    type Reply = Result<LeaveDisposition, RoomActorError>;

    async fn handle(
        &mut self,
        msg: LeaveByRealJid,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let reply: Self::Reply = async {
        let _handler_timer = MucOccupancyHandlerTimer::start("leave");
        // A tombstoned attempt never processes a fresh leave (it must not
        // evict a session that displaced it), but a RETAINED RETRY still
        // falls through to the JID fallback below: the tombstone only says
        // THIS attempt is dead, not that nothing is owed — a coalesced retry
        // can carry a displaced attempt while another nick's receipt is
        // still owed behind it (#1647, codex round 29).
        let attempt_superseded = self.departure_attempt_is_superseded(&msg.sender_jid, msg.attempt);
        if attempt_superseded && msg.origin != LeaveOrigin::RetainedRetry {
            return Ok(LeaveDisposition::Superseded {
                current_generation: self.room.session_generation(&msg.sender_jid),
            });
        }
        match self.replay_departure_receipt(msg.attempt) {
            // Replay only while the departure is still the latest truth: a
            // newer generation of this full JID (re-entered, even if it left
            // or was removed since) or a re-taken nick makes the retained
            // outcome stale; replaying it would evict a live occupant from
            // every client's roster or repeat a removal already announced.
            Some(super::RetainedDeparture::Stale) => {
                return Ok(LeaveDisposition::Superseded {
                    current_generation: self.room.session_generation(&msg.sender_jid),
                })
            }
            Some(super::RetainedDeparture::Current(receipt)) => {
                // A live session of this JID does NOT suppress the replay by
                // itself: a rejoin under a DIFFERENT nick never announced the
                // old nick's departure, so remaining occupants still owe its
                // unavailable fan-out. Only a re-taken nick (the same JID's
                // same-nick rejoin included — the departure freed it, so any
                // holder is a newer generation) makes the receipt
                // unreplayable; consume it then, or it vetoes
                // dormancy/sealing (`EffectsOwed`) forever while the janitor
                // has already dropped its retry.
                if self.nick_retaken(&receipt) {
                    self.discard_departure_receipt(receipt.attempt);
                    return Ok(LeaveDisposition::Superseded {
                        current_generation: self.room.session_generation(&msg.sender_jid),
                    });
                }
                return Ok(receipt_disposition(receipt));
            }
            None => {}
        }
        // Resolve occupancy before consulting the seal: a non-occupant's leave
        // is a pure memory read with nothing to project, and every disconnect
        // asks every local room — a sealed room must not mint retained
        // departures for sessions it never held.
        // #1107: collect EVERY nick this full JID occupies. Post-#1107
        // the join path refuses a second nick for the same full JID, so
        // this is normally a single entry — but pre-existing ghost
        // states (or direct state manipulation) must still converge on
        // disconnect, or the ghost lives forever: wrong occupant count,
        // fan-out to a dead session, room never dormant. Sorted for
        // deterministic primary-nick selection.
        let mut nicks: Vec<String> = self
            .room
            .occupants
            .values()
            .filter(|occupant| {
                self.room
                    .occupant_sessions(&occupant.nick)
                    .iter()
                    .any(|session| session == &msg.sender_jid)
            })
            .map(|occupant| occupant.nick.clone())
            .collect();
        nicks.sort();
        let Some(nick) = nicks.first().cloned() else {
            // The session is gone. If a departure of this full JID completed
            // but its reply was lost (unacknowledged receipt) — possibly under
            // a different attempt id that a coalesced retry no longer carries —
            // replay it now: the departure's effects are owed to someone and
            // the receipt is consumed exactly once.
            if msg.origin == LeaveOrigin::RetainedRetry {
                match self.replay_departure_receipt_for_jid(&msg.sender_jid, msg.cause) {
                    Some(super::RetainedDeparture::Stale) => {
                        return Ok(LeaveDisposition::Superseded {
                            current_generation: self.room.session_generation(&msg.sender_jid),
                        });
                    }
                    Some(super::RetainedDeparture::Current(receipt)) => {
                        if self.nick_retaken(&receipt) {
                            // Unreplayable: consume it (see the attempt-keyed
                            // replay above) instead of leaking an
                            // `EffectsOwed` veto forever.
                            self.discard_departure_receipt(receipt.attempt);
                            return Ok(LeaveDisposition::Superseded {
                                current_generation: self.room.session_generation(&msg.sender_jid),
                            });
                        }
                        return Ok(receipt_disposition(receipt));
                    }
                    None => {}
                }
            }
            return Ok(if attempt_superseded {
                LeaveDisposition::Superseded {
                    current_generation: self.room.session_generation(&msg.sender_jid),
                }
            } else {
                LeaveDisposition::NotOccupant
            });
        };
        // A tombstoned attempt (displaced by a newer departure) never
        // processes an actual leave: evicting the displacing departure's
        // replacement session is exactly what the tombstone forbids. The
        // retained-retry fallback above already drained anything owed.
        if attempt_superseded {
            return Ok(LeaveDisposition::Superseded {
                current_generation: self.room.session_generation(&msg.sender_jid),
            });
        }
        let Some(occupant) = self.room.occupant(&nick) else {
            return Ok(LeaveDisposition::NotOccupant);
        };
        // A session that joined after this attempt was minted is not the
        // attempt's target: a late retry (lost reply, then rejoin) must never
        // evict the live successor session, whatever selector it carries.
        if self
            .room
            .session_order(&msg.sender_jid)
            .is_some_and(|joined_order| joined_order > msg.attempt.order())
        {
            return Ok(LeaveDisposition::Superseded {
                current_generation: self.room.session_generation(&msg.sender_jid),
            });
        }
        if matches!(
            msg.session,
            LeaveSessionSelector::Generation(generation)
                if self.room.session_generation(&msg.sender_jid) != Some(generation)
        ) {
            return Ok(LeaveDisposition::Superseded {
                current_generation: self.room.session_generation(&msg.sender_jid),
            });
        }
        let departing_generation = self
            .room
            .session_order(&msg.sender_jid)
            .unwrap_or_else(next_occupancy_order);
        let departing_nick_generation = self.room.current_nickname_generation(&nick);
        let current_watermark = OccupancyWatermark::from_revision(self.occupancy_revision);
        let suppress_effects = match self.seal_state {
            super::RoomSealState::Inactive | super::RoomSealState::Destroying { .. }
                if self.durable_store.is_none() =>
            {
                true
            }
            super::RoomSealState::Inactive | super::RoomSealState::Destroying { .. } => {
                return Ok(LeaveDisposition::Deferred {
                    watermark: current_watermark,
                });
            }
            super::RoomSealState::OwnershipLost => return Err(RoomActorError::RoomSealed),
            super::RoomSealState::Open => false,
        };
        if matches!(
            msg.session,
            LeaveSessionSelector::JoinedAtOrBefore(watermark)
                if self
                    .room
                    .session_watermark(&msg.sender_jid)
                    .is_some_and(|current| current > watermark)
        ) {
            return Ok(LeaveDisposition::Superseded {
                current_generation: self.room.session_generation(&msg.sender_jid),
            });
        };
        let affiliation = occupant.affiliation;
        let role = occupant.role;
        let Ok(leaving_room_jid) = self.room.room_jid.clone().with_resource_str(&nick) else {
            tracing::warn!(room = %self.room.room_jid, %nick, "occupant state contains an invalid nickname");
            return Ok(LeaveDisposition::NotOccupant);
        };
        let remaining_occupants: Vec<FullJid> = self
            .room
            .occupants
            .values()
            .flat_map(|o| self.room.occupant_sessions(&o.nick))
            .filter(|jid| *jid != msg.sender_jid)
            .collect();
        let cleared_muji_state = self
            .room
            .muji_state
            .get(&nick)
            .is_some_and(|entries| entries.contains_key(&msg.sender_jid));
        let Some(durable_nick) = crate::muc::durable::MucOccupantNick::try_new(nick.clone()) else {
            tracing::warn!(room = %self.room.room_jid, %nick, "occupant state contains a non-durable nickname");
            return Ok(LeaveDisposition::NotOccupant);
        };
        let gate = if suppress_effects {
            ProjectionGate::Unfenced
        } else {
            match self
                .commit_projection(RoomProjection::OccupancyLeave {
                    occupant: msg.sender_jid.clone(),
                    nick: durable_nick.clone(),
                    cause: msg.cause,
                })
                .await
            {
                Ok(gate) => gate,
                Err(
                    super::DurablePersistError::OwnershipUnavailable
                    | super::DurablePersistError::PersistFailed,
                ) => {
                    return Ok(LeaveDisposition::Deferred {
                        watermark: current_watermark,
                    });
                }
                Err(
                    super::DurablePersistError::NotOwner
                    | super::DurablePersistError::CommitOutcomeUnknown,
                ) => {
                    return Err(RoomActorError::RoomSealed);
                }
            }
        };
        let occupant_count_before = self.room.occupant_count();
        self.project(gate, RoomProjectionKind::OccupancyLeave, |actor| {
            let removed_last_session = actor
                .room
                .remove_occupant_session(&nick, &msg.sender_jid)
                .unwrap_or(false);
            for ghost_nick in nicks.iter().skip(1) {
                actor
                    .room
                    .remove_occupant_session(ghost_nick, &msg.sender_jid);
            }
            let remaining_muji = if removed_last_session {
                None
            } else {
                actor.room.muji_for_nick(&nick)
            };
            let remaining_muji_sessions = if removed_last_session {
                Vec::new()
            } else {
                actor.room.muji_sessions_for_nick(&nick)
            };
            let remaining_nick_real_jid = if removed_last_session {
                None
            } else {
                actor
                    .room
                    .occupant(&nick)
                    .map(|occupant| occupant.real_jid.clone())
            };
            let occupant_count = actor.room.occupant_count();
            crate::metrics::record_muc_presence("leave");
            crate::metrics::adjust_muc_occupant_total(
                occupant_count as i64 - occupant_count_before as i64,
            );
            LeaveDisposition::Left(Box::new(LeaveOutcome {
                provenance: super::DepartureProvenance::Live,
                acknowledge: msg.attempt,
                // Infallible: the join path refuses a nick that does not
                // validate as a `MucOccupantNick`, so every occupant nick is
                // re-wrappable.
                nick: crate::muc::MucOccupantNick::try_new(nick.clone())
                    .expect("occupant nicks are validated at join"),
                affiliation,
                role,
                leaving_room_jid,
                remaining_occupants,
                removed_last_session,
                cleared_muji_state,
                remaining_muji,
                remaining_muji_sessions,
                remaining_nick_real_jid,
                occupant_count,
                is_persistent: actor.room.retained_when_empty(),
                occupancy_revision: actor.occupancy_revision,
            }))
        })
        .map(|disposition| match disposition {
            LeaveDisposition::Left(outcome) if suppress_effects => {
                self.retain_departure_receipt(super::DepartureReceipt {
                    attempt: msg.attempt,
                    jid: msg.sender_jid.clone(),
                    cause: msg.cause,
                    generation: departing_generation,
                    nick_generation: departing_nick_generation,
                    outcome: super::DepartureReceiptOutcome::Suppressed {
                        nick: durable_nick.clone(),
                        affiliation: outcome.affiliation,
                    },
                });
                LeaveDisposition::Suppressed {
                    nick: durable_nick,
                    affiliation: outcome.affiliation,
                    attempt: msg.attempt,
                }
            }
            LeaveDisposition::Left(outcome) => {
                self.retain_departure_receipt(super::DepartureReceipt {
                    attempt: msg.attempt,
                    jid: msg.sender_jid.clone(),
                    cause: msg.cause,
                    generation: departing_generation,
                    nick_generation: departing_nick_generation,
                    outcome: super::DepartureReceiptOutcome::Left(outcome.clone()),
                });
                LeaveDisposition::Left(outcome)
            }
            other => other,
        })
        .map_err(Self::map_projection_refusal)
        }
        .await;
        self.report_occupancy().await;
        reply
    }
}

pub struct PresenceUpdateData {
    pub sender_jid: FullJid,
}

impl kameo::message::Message<PresenceUpdateData> for RoomActor {
    type Reply = Result<Option<PresenceUpdateOutcome>, Infallible>;

    async fn handle(
        &mut self,
        msg: PresenceUpdateData,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let reply: Self::Reply = async {
            if !self.effectful_work_is_permitted().await {
                return Ok(None);
            }
            let Some(sender_occupant) = self.room.find_occupant_by_real_jid(&msg.sender_jid) else {
                return Ok(None);
            };
            let sender_nick = sender_occupant.nick.clone();
            let sender_real_jid = sender_occupant.real_jid.clone();
            let sender_role = sender_occupant.role;
            let sender_affiliation = sender_occupant.affiliation;
            let room_jid = self.room.room_jid.clone();
            let recipients = self
                .room
                .occupants
                .values()
                .flat_map(|o| self.room.occupant_sessions(&o.nick))
                .collect();
            Ok(Some(PresenceUpdateOutcome {
                sender_nick,
                sender_real_jid,
                sender_role,
                sender_affiliation,
                room_jid,
                recipients,
            }))
        }
        .await;
        self.report_occupancy().await;
        reply
    }
}

/// Upsert the `<muji xmlns='urn:xmpp:jingle:muji:0'/>` advertised
/// state (XEP-0272) for the calling session's nick. Returns a
/// presence-update outcome (occupant identity + room recipients) and
/// the post-update Muji state to embed in the broadcast.
///
/// XEP-0045 §5.1.3 / §7.1: the room is responsible for reflecting
/// in-room presence to every occupant. Sender authentication —
/// "the session is actually an occupant of this room" — happens
/// here via `find_occupant_by_real_jid`; if the sender isn't an
/// occupant, the actor returns `Ok(None)` and the caller falls
/// back to the regular join path.
impl RoomActor {
    /// A FullJID-keyed mutation presented with an occupancy generation applies
    /// only while the session still belongs to that generation: a connection
    /// replaced by a same-full-JID successor is superseded (#1703).
    fn session_is_superseded(
        &self,
        sender_jid: &FullJid,
        occupant: Option<OccupancySessionGeneration>,
    ) -> bool {
        occupant
            .is_some_and(|generation| self.room.session_generation(sender_jid) != Some(generation))
    }
}

pub struct UpsertMujiPresence {
    pub sender_jid: FullJid,
    pub muji: Muji,
    /// The connection's occupancy generation (#1703): the update applies
    /// only while the session still belongs to it (`None` = server-side
    /// callers that carry no connection).
    pub occupant: Option<OccupancySessionGeneration>,
}

/// Admission of a call advertisement may require a durable external fence.
/// Run the check in the actor turn so a terminal sweep cannot overtake
/// the authorization of a new advertisement in the mailbox.
pub struct UpsertMujiPresenceGuardedAsync {
    pub upsert: UpsertMujiPresence,
    pub authorize: Box<dyn FnOnce() -> futures::future::BoxFuture<'static, MarkerAdmission> + Send>,
}

/// What the room does with a call advertisement.
#[derive(Debug)]
pub enum MarkerAdmission {
    /// Show it to the room.
    Show,
    /// Keep it, telling only its sender, until [`ShowHeldMarker`]: the
    /// marker has contents and the SFU does not have its sender in the
    /// call. The presence is the one to relay then. A session whose active
    /// marker the room shows already keeps showing: only leaving hides it.
    Hold(Box<Presence>),
    /// Leave the room as it is: its previous call is still being cleared.
    Refuse,
}

#[derive(Debug)]
pub enum GuardedMujiPresenceOutcome {
    Applied(Box<MujiPresenceUpdateOutcome>),
    Superseded,
    Refused,
}

impl kameo::message::Message<UpsertMujiPresenceGuardedAsync> for RoomActor {
    type Reply = Result<GuardedMujiPresenceOutcome, Infallible>;

    async fn handle(
        &mut self,
        msg: UpsertMujiPresenceGuardedAsync,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if !self.effectful_work_is_permitted().await
            || self.session_is_superseded(&msg.upsert.sender_jid, msg.upsert.occupant)
            || self
                .room
                .find_occupant_by_real_jid(&msg.upsert.sender_jid)
                .is_none()
        {
            return Ok(GuardedMujiPresenceOutcome::Superseded);
        }
        let held = match (msg.authorize)().await {
            MarkerAdmission::Show => None,
            MarkerAdmission::Hold(stanza) => Some(stanza),
            MarkerAdmission::Refuse => return Ok(GuardedMujiPresenceOutcome::Refused),
        };
        Ok(self
            .upsert_muji_presence(msg.upsert, held)
            .map_or(GuardedMujiPresenceOutcome::Superseded, |outcome| {
                GuardedMujiPresenceOutcome::Applied(Box::new(outcome))
            }))
    }
}

pub struct ClearMujiPresence {
    pub sender_jid: FullJid,
    pub occupant: Option<OccupancySessionGeneration>,
}

/// Terminal cleanup carries an external durable lease. Check it in the
/// mailbox turn, not before enqueueing potentially delayed actor work.
pub struct ClearMujiPresenceGuardedAsync {
    pub clear: ClearMujiPresence,
    pub authorize: Box<dyn FnOnce() -> futures::future::BoxFuture<'static, bool> + Send>,
}

impl kameo::message::Message<ClearMujiPresenceGuardedAsync> for RoomActor {
    type Reply = Result<Option<ClearMujiPresenceOutcome>, Infallible>;

    async fn handle(
        &mut self,
        msg: ClearMujiPresenceGuardedAsync,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if !(msg.authorize)().await {
            return Ok(None);
        }
        kameo::message::Message::<ClearMujiPresence>::handle(self, msg.clear, ctx).await
    }
}

/// Read the full JIDs of occupant sessions currently advertising active
/// XEP-0272 Muji contents, held markers included. This narrow query lets
/// room-scoped convergence enumerate actor-owned state without exposing the
/// actor's complete room snapshot or relying on a node-local SFU registry.
pub struct GetActiveMujiSessions;

#[derive(Debug, Clone)]
pub struct MujiPresenceUpdateOutcome {
    pub update: PresenceUpdateOutcome,
    /// Exact Muji payload to reflect to the sending session. This
    /// preserves the XEP-0272 preparing echo even when another
    /// same-nick resource already has active contents.
    pub sender_muji: Option<Muji>,
    /// Aggregate Muji payload for the occupant nick. Other occupants
    /// receive this authoritative state so one resource's preparing
    /// update cannot hide a sibling resource's active call.
    pub active_muji: Option<Muji>,
    /// Exact per-session Muji payloads still advertised for this nick
    /// after the update.
    pub session_mujis: Vec<(FullJid, Muji)>,
    /// True when this update starts the room's active call state.
    pub active_call_started: bool,
    /// See [`MujiPresenceState::continues_call`].
    pub continues_call: bool,
    /// The room keeps `sender_muji` from the other occupants for now
    /// ([`MarkerAdmission::Hold`]).
    pub held: bool,
}

impl MujiPresenceUpdateOutcome {
    fn new(update: PresenceUpdateOutcome, state: MujiPresenceState, held: bool) -> Self {
        Self {
            update,
            sender_muji: state.sender_muji,
            active_muji: state.room_muji,
            session_mujis: state.session_mujis,
            active_call_started: state.active_call_started,
            continues_call: state.continues_call,
            held,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ClearMujiPresenceOutcome {
    Updated(Box<MujiPresenceUpdateOutcome>),
    Superseded,
}

impl kameo::message::Message<UpsertMujiPresence> for RoomActor {
    type Reply = Result<Option<MujiPresenceUpdateOutcome>, Infallible>;

    async fn handle(
        &mut self,
        msg: UpsertMujiPresence,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if !self.effectful_work_is_permitted().await {
            return Ok(None);
        }
        if self.session_is_superseded(&msg.sender_jid, msg.occupant) {
            return Ok(None);
        }
        Ok(self.upsert_muji_presence(msg, None))
    }
}

impl RoomActor {
    fn upsert_muji_presence(
        &mut self,
        msg: UpsertMujiPresence,
        held: Option<Box<Presence>>,
    ) -> Option<MujiPresenceUpdateOutcome> {
        let update = self.muji_update_of(&msg.sender_jid)?;
        let nick = &update.sender_nick;
        // Bound to the session that emitted it, so that session's leave
        // clears the call advertisement also while the occupant's other
        // sessions stay in the room.
        let shows_active = self
            .room
            .shown_muji_for_session(nick, &msg.sender_jid)
            .is_some_and(|muji| muji.is_active());
        let (state, held) = match held {
            Some(stanza) if !shows_active => (
                self.room
                    .hold_call_marker(nick, msg.sender_jid, msg.muji, stanza),
                true,
            ),
            _ => (
                self.room
                    .upsert_muji_presence(nick, msg.sender_jid, msg.muji),
                false,
            ),
        };
        Some(MujiPresenceUpdateOutcome::new(update, state, held))
    }

    /// Whom a change of `session`'s call marker is told, and about whom.
    fn muji_update_of(&self, session: &FullJid) -> Option<PresenceUpdateOutcome> {
        let occupant = self.room.find_occupant_by_real_jid(session)?;
        Some(PresenceUpdateOutcome {
            sender_nick: occupant.nick.clone(),
            sender_real_jid: occupant.real_jid.clone(),
            sender_role: occupant.role,
            sender_affiliation: occupant.affiliation,
            room_jid: self.room.room_jid.clone(),
            recipients: self
                .room
                .occupants
                .values()
                .flat_map(|o| self.room.occupant_sessions(&o.nick))
                .collect(),
        })
    }
}

/// Show the call marker the room holds for `session`, if it holds one and
/// `authorize` confirms, in the actor's turn, that the SFU has the session's
/// current occupancy in the call.
pub struct ShowHeldMarker {
    pub session: FullJid,
    pub authorize: Box<
        dyn FnOnce(OccupancySessionGeneration) -> futures::future::BoxFuture<'static, bool> + Send,
    >,
}

/// A held call marker the room now shows.
#[derive(Debug)]
pub struct ShownMarker {
    pub update: MujiPresenceUpdateOutcome,
    /// See [`InCallPresenceUpdateOutcome::in_call_sessions`].
    pub in_call_sessions: Vec<(FullJid, InCallPresenceState)>,
    /// The presence that carried the marker.
    pub stanza: Box<Presence>,
}

impl kameo::message::Message<ShowHeldMarker> for RoomActor {
    type Reply = Result<Option<Box<ShownMarker>>, Infallible>;

    async fn handle(
        &mut self,
        msg: ShowHeldMarker,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if !self.effectful_work_is_permitted().await {
            return Ok(None);
        }
        let Some(update) = self.muji_update_of(&msg.session) else {
            return Ok(None);
        };
        let nick = update.sender_nick.clone();
        let Some(occupant) = self.room.session_generation(&msg.session) else {
            return Ok(None);
        };
        if !self.room.holds_marker(&nick, &msg.session) || !(msg.authorize)(occupant).await {
            return Ok(None);
        }
        Ok(self
            .room
            .show_held_marker(&nick, &msg.session)
            .map(|(state, stanza)| {
                Box::new(ShownMarker {
                    update: MujiPresenceUpdateOutcome::new(update, state, false),
                    in_call_sessions: self.room.in_call_sessions_for_nick(&nick),
                    stanza,
                })
            }))
    }
}

impl kameo::message::Message<ClearMujiPresence> for RoomActor {
    type Reply = Result<Option<ClearMujiPresenceOutcome>, Infallible>;

    async fn handle(
        &mut self,
        msg: ClearMujiPresence,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if !self.effectful_work_is_permitted().await {
            return Ok(None);
        }
        let Some(update) = self.muji_update_of(&msg.sender_jid) else {
            return Ok(None);
        };
        if self.session_is_superseded(&msg.sender_jid, msg.occupant) {
            return Ok(Some(ClearMujiPresenceOutcome::Superseded));
        }
        let state = self
            .room
            .clear_muji_presence(&update.sender_nick, &msg.sender_jid);
        Ok(Some(ClearMujiPresenceOutcome::Updated(Box::new(
            MujiPresenceUpdateOutcome::new(update, state, false),
        ))))
    }
}

impl kameo::message::Message<GetActiveMujiSessions> for RoomActor {
    type Reply = Result<Vec<FullJid>, Infallible>;

    async fn handle(
        &mut self,
        _msg: GetActiveMujiSessions,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let mut sessions: Vec<FullJid> = self
            .room
            .muji_state
            .values()
            .flat_map(|entries| entries.iter())
            .filter(|(_, marker)| marker.is_active())
            .map(|(session, _)| session.clone())
            .collect();
        sessions.sort_by_key(ToString::to_string);
        Ok(sessions)
    }
}

/// Apply the calling session's `<in-call xmlns='urn:waddle:in-call:0'>`
/// presence state (#1029 raised hand / #1030 mute). Carried on the same
/// MUC presence as the XEP-0272 `<muji/>` advertisement but tracked
/// independently so muji handling stays single-purpose. Like
/// [`UpsertMujiPresence`] this authenticates the sender as a current
/// occupant; a non-occupant yields `Ok(None)` and the caller falls back
/// to the join path.
pub struct UpsertInCallState {
    pub sender_jid: FullJid,
    pub state: InCallPresenceState,
    /// See [`UpsertMujiPresence::occupant`].
    pub occupant: Option<OccupancySessionGeneration>,
}

#[derive(Debug, Clone)]
pub struct InCallPresenceUpdateOutcome {
    /// Resolved nick of the sending occupant (room-authoritative).
    pub sender_nick: String,
    /// Per-session in-call states for the nick after the update (only
    /// sessions advertising a non-empty state). The presence broadcaster
    /// decorates each reflected per-session presence with its owner's
    /// state from this list.
    pub in_call_sessions: Vec<(FullJid, InCallPresenceState)>,
}

impl kameo::message::Message<UpsertInCallState> for RoomActor {
    type Reply = Result<Option<InCallPresenceUpdateOutcome>, Infallible>;

    async fn handle(
        &mut self,
        msg: UpsertInCallState,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if !self.effectful_work_is_permitted().await {
            return Ok(None);
        }
        if self.session_is_superseded(&msg.sender_jid, msg.occupant) {
            return Ok(None);
        }
        let Some(sender_occupant) = self.room.find_occupant_by_real_jid(&msg.sender_jid) else {
            return Ok(None);
        };
        let sender_nick = sender_occupant.nick.clone();
        self.room
            .upsert_in_call_state(&sender_nick, msg.sender_jid.clone(), msg.state);
        let in_call_sessions = self.room.in_call_sessions_for_nick(&sender_nick);
        Ok(Some(InCallPresenceUpdateOutcome {
            sender_nick,
            in_call_sessions,
        }))
    }
}

pub struct PingSelfCheck {
    pub nick: String,
    pub sender_jid: FullJid,
}

impl kameo::message::Message<PingSelfCheck> for RoomActor {
    type Reply = Result<(), RoomActorError>;

    async fn handle(
        &mut self,
        msg: PingSelfCheck,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        if self.room.occupant(&msg.nick).is_none() {
            return Err(RoomActorError::OccupantNotFound(msg.nick.clone()));
        }
        // XEP-0410 server optimization: the self-ping succeeds iff THIS
        // session is joined under the pinged nick. A multi-session nick
        // (XEP-0045 multi-session join) keeps `occupant.real_jid` as the
        // FIRST session's full JID and appends later resources to
        // `occupant_sessions`, so the check must consult the full session
        // set — comparing only `real_jid` made every secondary device's
        // periodic self-ping fail with `not-acceptable` and rejoin-loop
        // (#1253).
        if !self
            .room
            .occupant_sessions(&msg.nick)
            .iter()
            .any(|session| session == &msg.sender_jid)
        {
            return Err(RoomActorError::OccupantNotFound(
                "Self-ping only allowed for own occupant".to_string(),
            ));
        }
        Ok(())
    }
}

pub struct ReconcileChannelBackedRoom {
    pub room_jid: BareJid,
    pub waddle_id: WaddleId,
    pub channel_id: ChannelId,
    pub desired_config: RoomConfig,
}

impl kameo::message::Message<ReconcileChannelBackedRoom> for RoomActor {
    type Reply = Result<(), super::RoomMutationError>;

    async fn handle(
        &mut self,
        msg: ReconcileChannelBackedRoom,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let reply: Self::Reply = async {
            let ReconcileChannelBackedRoom {
                room_jid,
                waddle_id,
                channel_id,
                desired_config,
            } = msg;
            // ADR-0017 Phase 3 Slice 7 FIX 2: verify ownership BEFORE mutating.
            self.gate_mutation().await?;
            let instant_name = room_jid.node().map(|node| node.to_string());
            let mut desired_config = desired_config;
            desired_config.description = self.room.config.description.clone();
            if !self.room.config.name.is_empty()
                && instant_name.as_deref() != Some(self.room.config.name.as_str())
            {
                desired_config.name = self.room.config.name.clone();
            }
            let desired_config = desired_config.normalized();
            self.commit_durable(
                RoomDurableMutation::Config {
                    config: desired_config.clone(),
                    waddle_id: waddle_id.clone(),
                    channel_id: channel_id.clone(),
                },
                RoomMutationEffects::none(),
            )
            .await?;
            self.room.waddle_id = waddle_id.into_string();
            self.room.channel_id = channel_id.into_string();
            self.replace_config(desired_config);
            self.config_revision = self.config_revision.saturating_add(1);
            self.advance_room_admission_revision();
            Ok(())
        }
        .await;
        self.report_occupancy().await;
        reply
    }
}

/// Best-effort resolver-affiliation sync for joins the presence handler
/// rejects BEFORE any actor message (members-only registration-required
/// and resolver Outcast → forbidden). Without it, a stale
/// resolver-derived affiliation inside a live room actor (written
/// before the revocation) lingers on the room's affiliation list —
/// visible via admin queries and XEP-0045 §7.x member lists — until the
/// room is evicted. Provenance-aware via
/// `MucRoom::update_affiliation_from_resolver`: explicit grants (bans,
/// creator Owner) are never touched, and `Affiliation::None` removes
/// resolver-derived entries.
pub struct SyncResolverAffiliation {
    pub jid: BareJid,
    pub affiliation: Affiliation,
    /// The `admission_revision` the caller's rejection decision was
    /// computed against (the room snapshot of that same join attempt).
    /// The sync applies only while neither room-wide admission policy nor
    /// this JID's admission/affiliation state has changed. A later successful
    /// join of the re-granted user therefore invalidates this delayed sync,
    /// while an unrelated occupant's join does not strand the repair.
    pub expected_admission_revision: u64,
}

/// Typed outcome of a [`SyncResolverAffiliation`] request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, kameo::Reply)]
pub enum ResolverAffiliationSyncOutcome {
    /// The resolver verdict was applied (or was already in effect).
    Applied {
        /// Exact actor revision after this repair. A single ordered worker
        /// may use it for a newer verdict computed from the same original
        /// snapshot. Scope-aware actor watermarks decide whether a follow-up
        /// remains fresh when another member mutates in between.
        admission_revision: u64,
    },
    /// The room's admission state changed since the caller snapshotted
    /// it; the stale sync was refused.
    StaleAdmissionRevision,
    /// The actor is sealed pending destruction (#1108); nothing to sync.
    RoomSealed,
    /// Exact room ownership could not be proven, so the resolver result was
    /// not allowed to mutate this actor's affiliation memory.
    OwnershipUnavailable,
    /// An invite compensation owns the invitee affiliation until its
    /// terminal result is acknowledged.
    InviteRollbackPending,
}

impl kameo::message::Message<SyncResolverAffiliation> for RoomActor {
    type Reply = ResolverAffiliationSyncOutcome;

    async fn handle(
        &mut self,
        msg: SyncResolverAffiliation,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let reply: Self::Reply = async {
            if self.reject_sealed_join().await.is_err() {
                return ResolverAffiliationSyncOutcome::RoomSealed;
            }
            match self.gate_join_ownership().await {
                Ok(()) => {}
                Err(RoomActorError::RoomSealed) => {
                    return ResolverAffiliationSyncOutcome::RoomSealed;
                }
                Err(_) => return ResolverAffiliationSyncOutcome::OwnershipUnavailable,
            }
            if self.invite_rollback_pending(&msg.jid) {
                return ResolverAffiliationSyncOutcome::InviteRollbackPending;
            }
            if !self.admission_revision_is_current(&msg.jid, msg.expected_admission_revision) {
                return ResolverAffiliationSyncOutcome::StaleAdmissionRevision;
            }
            // An applied change is itself an admission-relevant affiliation
            // change, so it bumps the revision like `ChangeAffiliation` —
            // any join admitted against the pre-sync snapshot retries.
            if self
                .room
                .update_affiliation_from_resolver(msg.jid.clone(), msg.affiliation)
                .is_some()
            {
                self.invalidate_invite_grant(&msg.jid);
                self.advance_member_admission_revision(&msg.jid);
            }
            ResolverAffiliationSyncOutcome::Applied {
                admission_revision: self.admission_revision,
            }
        }
        .await;
        self.report_occupancy().await;
        reply
    }
}

impl RoomActor {
    /// The departed nick is held by someone the departure did not account
    /// for: a different bare JID, or ANY occupant when the departure freed
    /// the nick (`removed_last_session`) — e.g. the same account back on a
    /// new resource. Replaying would announce a live occupant's departure.
    /// Sibling sessions of the same bare JID that still held the nick when
    /// the departure completed (`removed_last_session == false`) are the
    /// normal multi-resource case — but only while the nick is still that
    /// same generation: once the siblings left too and the nick was retaken
    /// (even by the same account), the captured roster/Muji state is stale.
    fn nick_retaken(&self, receipt: &super::DepartureReceipt) -> bool {
        let nick = receipt_nick(receipt);
        let holder = self.room.occupant(nick);
        let same_generation_and_account = |occupant: &Occupant| {
            occupant.real_jid.to_bare() == receipt.jid.to_bare()
                && self.room.current_nickname_generation(nick) == receipt.nick_generation
        };
        match &receipt.outcome {
            // A non-final departure captured its siblings' roster/Muji state:
            // replayable only while those siblings (same account, same nick
            // generation) still hold the nick — an absent nick means they
            // left too and the captured state would resurrect it.
            super::DepartureReceiptOutcome::Left(outcome) if !outcome.removed_last_session => {
                !holder.is_some_and(same_generation_and_account)
            }
            // The departure freed the nick: anyone holding it now is a newer
            // generation (the same account on a new resource included).
            super::DepartureReceiptOutcome::Left(_) => holder.is_some(),
            super::DepartureReceiptOutcome::Suppressed { .. } => {
                holder.is_some_and(|occupant| !same_generation_and_account(occupant))
            }
        }
    }
}

fn receipt_nick(receipt: &super::DepartureReceipt) -> &str {
    receipt.nick().as_str()
}

fn receipt_disposition(receipt: super::DepartureReceipt) -> LeaveDisposition {
    let attempt = receipt.attempt;
    match receipt.outcome {
        super::DepartureReceiptOutcome::Left(mut outcome) => {
            outcome.acknowledge = attempt;
            outcome.provenance = super::DepartureProvenance::ReplayedReceipt;
            LeaveDisposition::Left(outcome)
        }
        super::DepartureReceiptOutcome::Suppressed { nick, affiliation } => {
            LeaveDisposition::Suppressed {
                nick,
                affiliation,
                attempt,
            }
        }
    }
}

/// One occupant recovered from the room's durable occupancy rows.
#[derive(Debug, Clone)]
pub struct RecoveredOccupant {
    pub real_jid: FullJid,
    pub nick: String,
    pub role: Role,
    pub affiliation: Affiliation,
    /// Generation of the connection that joined.
    pub session: OccupancySessionGeneration,
    /// Identity of the occupancy the row records, which the seated session
    /// keeps: a change of the room's owner is not a new occupancy. `None`
    /// for a row that records none.
    pub seat: Option<waddle_xmpp_core::OccupancySeatId>,
}

/// What seating a room's recovered occupants did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveredSeating {
    /// Occupants seated by this call.
    pub seated: usize,
    /// Rows that were not seated and were removed from the record: the
    /// connection generation is no longer the one the occupancy authority
    /// holds for the full JID, the nick is held by another account, or the
    /// row belongs to an earlier room of the same address.
    pub discarded: usize,
    /// Whether the record matches the roster after this call.
    pub recorded: bool,
}

/// Seat occupants a node recovered from durable occupancy after it took the
/// room's claim.
///
/// The predecessor's actor held these occupants in memory only. Each one is
/// seated the way a join seats it: a join projection commits under the
/// room's claim, which also proves that the row's connection generation is
/// still the one the occupancy authority holds for the full JID, and the
/// occupant is added with its affiliation from the room's restored
/// affiliation list, the remote-occupant flags a join derives from
/// `local_domain`, a new occupancy watermark and a new occupancy order.
/// The occupancy keeps the identity its row records.
/// The recorded role is kept when the recorded affiliation is still the
/// occupant's affiliation; otherwise the role follows the affiliation.
/// Nothing is broadcast.
///
/// What a join establishes outside durable state is not restored: an
/// affiliation the channel resolver granted, voice requests, pending
/// mediated invitations, call and Muji session state and rate-limit state.
///
/// A row is not seated when its generation is no longer current, when its
/// nick is held by another account, or when this actor created the room
/// (the row then belongs to an earlier room of the same address). The
/// report that ends this call removes such rows from the record and adds
/// occupants the record lacks. A commit that fails for another reason ends
/// the call with an error and removes nothing.
pub struct SeedRecoveredOccupants {
    pub occupants: Vec<RecoveredOccupant>,
    /// The server's own domain, as a join handler passes it.
    pub local_domain: String,
}

impl kameo::message::Message<SeedRecoveredOccupants> for RoomActor {
    type Reply = Result<RecoveredSeating, RoomActorError>;

    async fn handle(
        &mut self,
        msg: SeedRecoveredOccupants,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.reject_sealed_effects().await?;
        self.ensure_restored_before_join().await?;
        self.gate_join_ownership().await?;
        let created_here = self.created_by_this_actor();
        self.adopt_recorded_occupancy(msg.occupants.iter().map(|recovered| {
            crate::muc::durable::RoomOccupancySeat {
                occupant: recovered.real_jid.clone(),
                nick: recovered.nick.clone(),
                role: recovered.role,
                affiliation: recovered.affiliation,
                session: recovered.session,
                seat: recovered.seat,
            }
        }));
        let mut seating = RecoveredSeating::default();
        for recovered in msg.occupants {
            let already_seated = self
                .room
                .find_nick_by_real_jid(&recovered.real_jid)
                .is_some()
                && self.room.session_generation(&recovered.real_jid) == Some(recovered.session);
            if already_seated {
                continue;
            }
            let held_by_another = self
                .room
                .occupant(&recovered.nick)
                .is_some_and(|holder| holder.real_jid.to_bare() != recovered.real_jid.to_bare());
            let seated_under_another_nick = self
                .room
                .find_nick_by_real_jid(&recovered.real_jid)
                .is_some();
            let Some(durable_nick) =
                crate::muc::durable::MucOccupantNick::try_new(recovered.nick.clone())
            else {
                seating.discarded += 1;
                continue;
            };
            if created_here || held_by_another || seated_under_another_nick {
                seating.discarded += 1;
                continue;
            }
            let join_order = next_occupancy_order();
            let gate = match self
                .commit_recovered_join(RoomProjection::OccupancyJoin {
                    occupant: recovered.real_jid.clone(),
                    nick: durable_nick,
                    session: recovered.session,
                })
                .await
            {
                Ok(gate) => gate,
                Err(super::RecoveredJoinRefusal::StaleGeneration) => {
                    seating.discarded += 1;
                    continue;
                }
                Err(super::RecoveredJoinRefusal::Persist(error)) => {
                    return Err(Self::map_projection_commit_error(error));
                }
            };
            let local_domain = msg.local_domain.as_str();
            self.project(gate, RoomProjectionKind::OccupancyJoin, |actor| {
                let occupant_count_before = actor.room.occupant_count();
                let nick_was_held = actor.room.occupant(&recovered.nick).is_some();
                let joined_at =
                    OccupancyWatermark::from_revision(actor.occupancy_revision.saturating_add(1));
                let affiliation = actor
                    .room
                    .add_occupant_with_affiliation(
                        recovered.real_jid.clone(),
                        recovered.nick.clone(),
                        Some(local_domain),
                        joined_at,
                        recovered.session,
                    )
                    .affiliation;
                // A second session of a seated nick shares that occupant's
                // role. A first session keeps its recorded role while the
                // affiliation it was recorded with still holds.
                if !nick_was_held && affiliation == recovered.affiliation {
                    if let Some(occupant) = actor.room.occupants.get_mut(&recovered.nick) {
                        occupant.role = recovered.role;
                    }
                }
                actor
                    .room
                    .set_session_order(&recovered.real_jid, join_order);
                actor
                    .room
                    .set_session_generation(&recovered.real_jid, recovered.session);
                actor
                    .room
                    .set_session_seat(&recovered.real_jid, recovered.seat);
                actor.note_session_joined(&recovered.real_jid);
                actor.occupancy_revision = actor.occupancy_revision.saturating_add(1);
                crate::metrics::adjust_muc_occupant_total(
                    actor.room.occupant_count() as i64 - occupant_count_before as i64,
                );
            })
            .map_err(Self::map_projection_refusal)?;
            seating.seated += 1;
        }
        seating.recorded = self.report_occupancy().await;
        Ok(seating)
    }
}

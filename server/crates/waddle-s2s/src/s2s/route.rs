//! S2S routing (ADR-0020 transport, D7 and D10; gates G8, G10 and G23).
//!
//! [`S2sRouter`] is the stanza sink of inbound S2S streams and the remote
//! route of local entities when S2S is enabled:
//!
//! - [`RemotePrincipal`]: the typed identity of a remote sender, built from
//!   a stanza's `from` and the inbound stream that authenticated its
//!   domain; never a local session or account.
//! - [`reach`]: what a stanza from an S2S stream may reach (D10, D7), the
//!   code form of the inventory gate G23 requires.
//! - [`IqCorrelations`]: pending IQ requests across S2S, completed at most
//!   once with expiry, shared by every replica through the deployment's
//!   database ([`SqlIqCorrelations`]).
//! - [`LocalDelivery`]: how a correlated response, an error, or the traffic
//!   of a remote room reaches a local resource, and whether the recipient's
//!   blocking list applies to it ([`LocalOrigin`]).
//! - [`RemoteRoomStore`]: the remote rooms local resources occupy or are
//!   joining, whose presence and messages are exempt from D7 in both
//!   directions (XEP-0045), shared by every replica through the
//!   deployment's database ([`SqlRemoteRoomStore`]), with the cached
//!   answers on which remote JIDs are rooms.
//! - [`LocalAccounts`]: the account side of traffic between remote senders
//!   and local accounts (D7, gate G18); attaching it enables that traffic
//!   in both directions.
//!
//! - [`LocalRooms`]: the rooms of this deployment as remote occupants
//!   reach them (ADR-0020 D10; XEP-0045, with XEP-0030, XEP-0199 and
//!   XEP-0313), and [`SeatStore`] with [`SeatIndex`]: the seats those
//!   occupants hold, with the stream evidence each was admitted under.
//!   Without a room host attached the MUC service refuses remote senders.
//!
//! - [`LocalSpaces`]: the Spaces of this deployment as accounts at other
//!   servers reach them (ADR-0020 D10; XEP-0503 over XEP-0060), and the
//!   event notifications of those Spaces for remote subscribers
//!   ([`S2sRouter::offer_space_event`]). Without a Spaces host attached the
//!   Spaces service refuses remote senders.
//!
//! The decisions, the handoff contract and the reachability inventory are
//! recorded in `server/docs/planning/s2s-routing-2047.md`, and those of
//! account traffic in `server/docs/planning/s2s-account-traffic-2047.md`.

mod accounts;
mod bounded;
mod correlation;
mod evidence;
mod local;
mod local_rooms;
mod local_spaces;
mod occupancy;
mod placement;
mod policy;
mod principal;
mod publications;
mod rate_limit;
mod reach;
mod replies;
mod room_delivery;
mod rooms;
mod router;
mod seats;
mod served;
pub mod server_answers;
mod space_grants;
mod telemetry;

pub use accounts::{
    carries_dm_pin, is_account_presence, is_outbound_account_traffic, is_room_invitation,
    AccountWork, LocalAccounts, MAX_ACCOUNT_REPLIES,
};
pub use correlation::{
    CorrelationDirection, CorrelationError, CorrelationKey, CorrelationOwner, IqCorrelations,
    PendingRequest, RequestKind, SqlIqCorrelations, MAX_CORRELATED_ADDRESS_BYTES,
    MAX_REQUEST_ID_BYTES,
};
pub use evidence::{
    load_space_deletion_remote_audience, load_space_deletion_remote_recipient,
    load_space_subscriptions_of_node, NoSeats, PersistedSpaceSubscription,
    PersistedSpaceSubscriptionError, PersistedSpaceSubscriptionGrant, SeatEvidence, StreamEvidence,
};
pub use local::{LocalDelivery, LocalDeliveryOutcome, LocalOrigin};
pub use local_rooms::{
    CarriedRoomOutcome, CarriedRoomRequest, LocalRooms, RoomPlacement, RoomReplies, RoomRequest,
    SeatChange, SeatEnd, Taken, HOLDER_ASK_LIMIT, SERVICE_LISTING_LIMIT,
};
pub use local_spaces::{
    LocalSpaces, SpacePublication, SpaceReply, SpaceRequest, MAX_SPACE_REPLIES,
};
pub use occupancy::{
    InsertOutcome, Occupancy, OccupancyPhase, RemoteRoomStore, RoomLimits, RoomStoreError,
    RoomVerdict, SqlRemoteRoomStore, MAX_JOIN_ID_BYTES, MAX_OCCUPANCY_ADDRESS_BYTES,
};
pub use policy::{
    InboundContext, InboundPolicies, InboundRequestKind, InboundRequestPolicy, PolicyDecision,
    PolicyRefusal, RateScope,
};
pub use principal::{CarriedPrincipal, PrincipalError, RemotePrincipal};
pub use publications::{
    id as publication_id, job_of as publication_job, PublicationAnswer, PublicationAnswers,
    PublicationOutcome, PUBLICATION_ID_PREFIX,
};
pub use rate_limit::ProfileRateLimit;
pub use reach::{
    reach, InboundReach, LocalTarget, ProfileRequest, Reachable, Refusal, RoomOperation,
    SpaceOperation,
};
pub use router::{
    is_unanswered_message, RouterLimits, RouterOptions, S2sRouter, SpaceDeletionCompletion,
};
pub use seats::{
    Deferred, Holding, JoinAnswer, Seat, SeatIndex, SeatInsert, SeatLimits, SeatStore,
    SeatStoreError, SqlSeatStore, MAX_SEAT_ADDRESS_BYTES,
};
pub use served::{ServedSource, ServedTenants};
pub use space_grants::{RemoteSpaceGrant, SpaceBookmarkVersionToken, SpaceDeletionGrant};

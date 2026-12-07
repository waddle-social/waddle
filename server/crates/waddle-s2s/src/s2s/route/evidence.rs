//! Stream evidence recorded for remote principals, seats, and Space subscriptions.

use jid::BareJid;
use uuid::Uuid;
use waddle_db::{Database, Row, Transaction};

use crate::s2s::conn::{AuthenticationStrength, VerifiedPeerStream};
use crate::s2s::route::RemotePrincipal;
use crate::s2s::verify::TrustProfileKind;

/// What an inbound S2S stream proved about the principal whose request it
/// carried: how its domain authenticated and, when it presented a
/// certificate, the trust profile that certificate was verified under.
///
/// Outside test support it is built only from a [`RemotePrincipal`], which
/// only a verified inbound stream produces, from a [`VerifiedPeerStream`],
/// [`Self::co_hosted`], or decoded inside `waddle-s2s` from durable storage
/// (`s2s_local_room_seats`, `s2s_space_subscriptions`, and
/// `host_grant_space_deletion_audience`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamEvidence {
    strength: AuthenticationStrength,
    trust_profile: Option<TrustProfileKind>,
}

impl StreamEvidence {
    /// The evidence of the stream `principal` arrived on.
    pub fn of(principal: &RemotePrincipal) -> Self {
        Self {
            strength: principal.strength(),
            trust_profile: principal.trust_profile(),
        }
    }

    /// The evidence of a verified peer stream.
    pub fn of_stream(stream: &VerifiedPeerStream) -> Self {
        Self {
            strength: stream.strength(),
            trust_profile: stream.trust_profile(),
        }
    }

    /// The evidence of a request of an account of another tenant this
    /// server process hosts ([`RemotePrincipal::co_hosted`]): no stream
    /// carried it, and this process authenticated the account itself.
    ///
    /// It reads as `pkix` strength without a trust profile, which no stream
    /// has: SASL EXTERNAL always verifies a certificate under a profile. So
    /// it never stands for a stream, and `RemoteWitness::privilege_honoured`
    /// never holds for it.
    pub fn co_hosted() -> Self {
        Self {
            strength: AuthenticationStrength::Pkix,
            trust_profile: None,
        }
    }

    /// Whether this is [`Self::co_hosted`] evidence.
    pub fn is_co_hosted(&self) -> bool {
        *self == Self::co_hosted()
    }

    /// The evidence a seat recorded when its join was admitted, or a
    /// subscription to a Space when its request was: what the row holds,
    /// written from the [`RemotePrincipal`] whose request established it.
    /// Only the seat store and [`load_space_subscriptions_of_node`] decode
    /// stored rows into evidence.
    pub(crate) fn recorded(
        strength: AuthenticationStrength,
        trust_profile: Option<TrustProfileKind>,
    ) -> Self {
        Self {
            strength,
            trust_profile,
        }
    }

    /// Evidence as given, for suites that decide without a live stream.
    #[cfg(feature = "test-support")]
    pub fn for_test(
        strength: AuthenticationStrength,
        trust_profile: Option<TrustProfileKind>,
    ) -> Self {
        Self {
            strength,
            trust_profile,
        }
    }

    pub fn strength(&self) -> AuthenticationStrength {
        self.strength
    }

    pub fn trust_profile(&self) -> Option<TrustProfileKind> {
        self.trust_profile
    }
}

pub(crate) fn decode_recorded(
    strength: &str,
    trust_profile: Option<&str>,
) -> Result<StreamEvidence, &'static str> {
    let strength = match strength {
        "pkix" => AuthenticationStrength::Pkix,
        "dialback" => AuthenticationStrength::Dialback,
        _ => return Err("an unknown authentication strength"),
    };
    let trust_profile = match trust_profile {
        None => None,
        Some("public_webpki") => Some(TrustProfileKind::PublicWebPki),
        Some("private_ca") => Some(TrustProfileKind::PrivateCa),
        Some(_) => return Err("an unknown trust profile"),
    };
    Ok(StreamEvidence::recorded(strength, trust_profile))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSpaceSubscriptionGrant {
    pub lifecycle: String,
    pub incarnation: String,
    pub generation: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSpaceSubscription {
    pub raw_account: String,
    pub account: BareJid,
    pub evidence: StreamEvidence,
    pub snapshot: Uuid,
    pub grant: Option<PersistedSpaceSubscriptionGrant>,
}

#[derive(Debug, thiserror::Error)]
pub enum PersistedSpaceSubscriptionError {
    #[error(transparent)]
    Database(#[from] waddle_db::DatabaseError),
    #[error("{0}")]
    Corrupt(String),
}

fn corrupt_space_row(error: impl std::fmt::Display) -> PersistedSpaceSubscriptionError {
    PersistedSpaceSubscriptionError::Corrupt(error.to_string())
}

fn decode_space_subscription_row(
    row: &Row,
) -> Result<PersistedSpaceSubscription, PersistedSpaceSubscriptionError> {
    let raw_account: String = row.get(0).map_err(corrupt_space_row)?;
    let strength: String = row.get(1).map_err(corrupt_space_row)?;
    let trust_profile: Option<String> = row.get(2).map_err(corrupt_space_row)?;
    let snapshot: String = row.get(3).map_err(corrupt_space_row)?;
    let evidence =
        decode_recorded(&strength, trust_profile.as_deref()).map_err(corrupt_space_row)?;
    let grant = match (
        row.get::<Option<String>>(4).map_err(corrupt_space_row)?,
        row.get::<Option<String>>(5).map_err(corrupt_space_row)?,
        row.get::<Option<i64>>(6).map_err(corrupt_space_row)?,
    ) {
        (None, None, None) => None,
        (Some(lifecycle), Some(incarnation), Some(generation)) => {
            Some(PersistedSpaceSubscriptionGrant {
                lifecycle,
                incarnation,
                generation,
            })
        }
        _ => return Err(corrupt_space_row("incomplete subscription grant identity")),
    };
    let account = raw_account.parse().map_err(corrupt_space_row)?;
    Ok(PersistedSpaceSubscription {
        raw_account,
        account,
        evidence,
        snapshot: snapshot.parse().map_err(corrupt_space_row)?,
        grant,
    })
}

pub async fn load_space_subscriptions_of_node(
    db: &Database,
    service: &BareJid,
    node: &str,
    node_created_at_ms: i64,
    not_before_ms: i64,
    limit: i64,
) -> Result<Vec<PersistedSpaceSubscription>, PersistedSpaceSubscriptionError> {
    let guard = db.guard().await?;
    let mut rows = guard
        .query(
            "SELECT subscriber_jid, strength, trust_profile, snapshot_generation, \
             grant_lifecycle_id, grant_authority_incarnation, grant_generation \
             FROM s2s_space_subscriptions \
             WHERE service_jid = ? AND node_name = ? AND node_created_at_ms = ? \
             AND subscribed_at_ms >= ? \
             ORDER BY subscriber_jid ASC LIMIT ?",
            waddle_db::db_params![
                service.as_str(),
                node,
                node_created_at_ms,
                not_before_ms,
                limit
            ],
        )
        .await?;
    let mut subscriptions = Vec::new();
    while let Some(row) = rows.next().await? {
        subscriptions.push(decode_space_subscription_row(&row)?);
    }
    Ok(subscriptions)
}

pub async fn load_space_deletion_remote_audience(
    tx: &mut Transaction<'_>,
    incarnation: &str,
    lifecycle: &str,
    limit: i64,
) -> Result<Vec<PersistedSpaceSubscription>, PersistedSpaceSubscriptionError> {
    let mut rows = tx
        .query(
            "SELECT subject_jid, strength, trust_profile, snapshot_generation,
                    lifecycle_id, ?::text, grant_generation
               FROM host_grant_space_deletion_audience
              WHERE lifecycle_id = ? AND delivery_kind = 'remote' ORDER BY subject_jid LIMIT ?",
            waddle_db::db_params![incarnation, lifecycle, limit],
        )
        .await?;
    let mut subscriptions = Vec::new();
    while let Some(row) = rows.next().await? {
        subscriptions.push(decode_space_subscription_row(&row)?);
    }
    Ok(subscriptions)
}

pub async fn load_space_deletion_remote_recipient(
    tx: &mut Transaction<'_>,
    incarnation: &str,
    lifecycle: &str,
    subject: &str,
) -> Result<Option<PersistedSpaceSubscription>, PersistedSpaceSubscriptionError> {
    let mut rows = tx
        .query(
            "SELECT subject_jid, strength, trust_profile, snapshot_generation,
                    lifecycle_id, ?::text, grant_generation
               FROM host_grant_space_deletion_audience
              WHERE lifecycle_id = ? AND delivery_kind = 'remote' AND subject_jid = ?",
            waddle_db::db_params![incarnation, lifecycle, subject],
        )
        .await?;
    let Some(row) = rows.next().await? else {
        return Ok(None);
    };
    Ok(Some(decode_space_subscription_row(&row)?))
}

/// The stream evidence the seats of remote occupants of local rooms were
/// admitted under, as the replica that seats them holds it.
///
/// A remote occupant's seat is established by a join an inbound S2S stream
/// carried, and records what that stream proved. A decision that names a
/// seated remote occupant without a request of its own (the audience of a
/// room acceptance, the revocation sweep, the seats restored after a room's
/// claim moved) decides it on that evidence instead of on none. Admission
/// and trusted-home status are still evaluated at each decision, from the
/// snapshot the replica runs: a seat records only what its stream proved.
pub trait SeatEvidence: Send + Sync {
    /// The evidence of every seat `account` holds in `room` on this
    /// replica; empty when it holds none here.
    fn of_account(&self, room: &BareJid, account: &BareJid) -> Vec<StreamEvidence>;
}

impl std::fmt::Debug for dyn SeatEvidence + '_ {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SeatEvidence")
    }
}

/// A replica that seats no remote occupant: S2S is off, or the decision is
/// made where no seat is held.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSeats;

impl SeatEvidence for NoSeats {
    fn of_account(&self, _room: &BareJid, _account: &BareJid) -> Vec<StreamEvidence> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::decode_recorded;
    use crate::s2s::conn::AuthenticationStrength;
    use crate::s2s::verify::TrustProfileKind;

    #[test]
    fn decode_recorded_accepts_all_valid_stream_evidence_pairs() {
        let cases = [
            ("pkix", None, AuthenticationStrength::Pkix, None, true),
            (
                "pkix",
                Some("public_webpki"),
                AuthenticationStrength::Pkix,
                Some(TrustProfileKind::PublicWebPki),
                false,
            ),
            (
                "pkix",
                Some("private_ca"),
                AuthenticationStrength::Pkix,
                Some(TrustProfileKind::PrivateCa),
                false,
            ),
            (
                "dialback",
                None,
                AuthenticationStrength::Dialback,
                None,
                false,
            ),
            (
                "dialback",
                Some("public_webpki"),
                AuthenticationStrength::Dialback,
                Some(TrustProfileKind::PublicWebPki),
                false,
            ),
            (
                "dialback",
                Some("private_ca"),
                AuthenticationStrength::Dialback,
                Some(TrustProfileKind::PrivateCa),
                false,
            ),
        ];
        for (strength_str, profile_str, expected_strength, expected_profile, expected_co_hosted) in
            cases
        {
            let decoded =
                decode_recorded(strength_str, profile_str).expect("valid stream evidence decodes");
            assert_eq!(decoded.strength(), expected_strength);
            assert_eq!(decoded.trust_profile(), expected_profile);
            assert_eq!(decoded.is_co_hosted(), expected_co_hosted);
        }
    }

    #[test]
    fn decode_recorded_rejects_unknown_codes() {
        assert_eq!(
            decode_recorded("unknown", None),
            Err("an unknown authentication strength")
        );
        assert_eq!(
            decode_recorded("dialback", Some("other_ca")),
            Err("an unknown trust profile")
        );
    }
}

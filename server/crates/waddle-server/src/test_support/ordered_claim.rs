//! Opaque test access to the dark ordered-claim lab.

use jid::BareJid;
use waddle_xmpp::pending_delivery::{PendingRowId, SmSessionId};

use crate::db::DatabasePool;
use crate::pending_delivery::database::ordered_claim::{
    self, OrderedClaimAttempt, OrderedClaimAuthority, OrderedClaimError, OrderedClaimObservation,
    OrderedClaimPhase,
};

/// A lab over one pool; it exposes no database, transaction, or SQL.
pub struct OrderedClaimLab(OrderedClaimAuthority);

/// A same-process attempt retaining its internally minted token.
#[derive(Clone)]
pub struct OrderedClaimAttemptLab(OrderedClaimAttempt);

/// A positively observed row at one instant.
#[derive(Debug)]
pub struct OrderedClaimObservationLab(OrderedClaimObservation);

impl OrderedClaimObservationLab {
    pub fn row_id(&self) -> &PendingRowId {
        self.0.row_id()
    }

    pub fn phase(&self) -> OrderedClaimPhase {
        self.0.phase()
    }
}

impl OrderedClaimLab {
    pub fn attempt(
        &self,
        recipient: BareJid,
        session: SmSessionId,
        limit: usize,
    ) -> Result<OrderedClaimAttemptLab, OrderedClaimError> {
        self.0
            .attempt(recipient, session, limit)
            .map(OrderedClaimAttemptLab)
    }
}

fn wrap(rows: Vec<OrderedClaimObservation>) -> Vec<OrderedClaimObservationLab> {
    rows.into_iter().map(OrderedClaimObservationLab).collect()
}

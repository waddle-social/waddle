//! Whose a visitor's owner or admin standing is (#3349, ADR-0020 D8).
//!
//! A visitor is an account of another tenant on this server process. The
//! standing itself stays where every room standing is, in the room's
//! authorization store. This table, in the owning tenant's own database,
//! binds it to the lineage of the database the visitor's home had when the
//! standing was granted. A standing counts only while the two agree, so
//! another holder of the same domain inherits nothing.
//!
//! A room's rows end with its catalog row, in the same transaction
//! (`visitor_standings_end_with_room`).

use std::str::FromStr;

use jid::BareJid;

use crate::db::lineage::LineageUuid;
use crate::db::{Database, DatabaseError, Row};

/// A standing that is bound to the visitor's home.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundStanding {
    Owner,
    Admin,
}

impl BoundStanding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
        }
    }
}

impl FromStr for BoundStanding {
    type Err = DatabaseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "owner" => Ok(Self::Owner),
            "admin" => Ok(Self::Admin),
            other => Err(unreadable(format!("unknown standing '{other}'"))),
        }
    }
}

/// The standing a grant bound, and the home it was granted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandingBinding {
    pub standing: BoundStanding,
    /// The lineage of the home tenant's own database at the grant.
    pub home: LineageUuid,
}

/// A room as its tenant's catalog names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundRoom<'a> {
    /// The `tenant_id` of the room's `channels` row.
    pub tenant: &'a str,
    /// The `id` of the room's `channels` row.
    pub channel: &'a str,
}

/// The bindings of the standings visitors hold in one tenant's rooms.
#[derive(Clone)]
pub struct VisitorStandingStore {
    db: Database,
}

impl VisitorStandingStore {
    /// The bindings in `db`, the owning tenant's database.
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// The binding of `account`'s standing in `room`. A row that cannot be
    /// read is an error, which a caller deciding authority treats as none.
    pub async fn binding(
        &self,
        room: BoundRoom<'_>,
        account: &BareJid,
    ) -> Result<Option<StandingBinding>, DatabaseError> {
        let guard = self.db.guard().await?;
        let mut rows = guard
            .query(
                "SELECT standing, home_lineage FROM visitor_standings \
                 WHERE tenant_id = ? AND scope_kind = 'room' AND scope_id = ? AND account = ?",
                crate::db_params![room.tenant, room.channel, account.as_str()],
            )
            .await?;
        rows.next().await?.map(|row| decode(&row, 0)).transpose()
    }

    /// Every binding of `room`, by account.
    pub async fn of_room(
        &self,
        room: BoundRoom<'_>,
    ) -> Result<Vec<(BareJid, StandingBinding)>, DatabaseError> {
        let guard = self.db.guard().await?;
        let mut rows = guard
            .query(
                "SELECT account, standing, home_lineage FROM visitor_standings \
                 WHERE tenant_id = ? AND scope_kind = 'room' AND scope_id = ? ORDER BY account",
                crate::db_params![room.tenant, room.channel],
            )
            .await?;
        let mut bindings = Vec::new();
        while let Some(row) = rows.next().await? {
            let account: String = row.get(0)?;
            let account = account.parse().map_err(unreadable)?;
            bindings.push((account, decode(&row, 1)?));
        }
        Ok(bindings)
    }

    /// Bind `account`'s standing in `room`, replacing what was bound.
    pub async fn bind(
        &self,
        room: BoundRoom<'_>,
        account: &BareJid,
        binding: StandingBinding,
    ) -> Result<(), DatabaseError> {
        self.db
            .guard()
            .await?
            .execute(
                "INSERT INTO visitor_standings \
                 (tenant_id, scope_kind, scope_id, account, standing, home_lineage) \
                 VALUES (?, 'room', ?, ?, ?, ?) \
                 ON CONFLICT (tenant_id, scope_kind, scope_id, account) DO UPDATE SET \
                 standing = excluded.standing, home_lineage = excluded.home_lineage",
                crate::db_params![
                    room.tenant,
                    room.channel,
                    account.as_str(),
                    binding.standing.as_str(),
                    binding.home.to_string()
                ],
            )
            .await?;
        Ok(())
    }

    /// Remove the binding `expected` of `account` in `room`. A binding
    /// another replica has replaced since it was read stays: it belongs to
    /// the later grant. Returns whether a row was removed.
    pub async fn unbind(
        &self,
        room: BoundRoom<'_>,
        account: &BareJid,
        expected: StandingBinding,
    ) -> Result<bool, DatabaseError> {
        let removed = self
            .db
            .guard()
            .await?
            .execute(
                "DELETE FROM visitor_standings \
                 WHERE tenant_id = ? AND scope_kind = 'room' AND scope_id = ? AND account = ? \
                 AND standing = ? AND home_lineage = ?",
                crate::db_params![
                    room.tenant,
                    room.channel,
                    account.as_str(),
                    expected.standing.as_str(),
                    expected.home.to_string()
                ],
            )
            .await?;
        Ok(removed > 0)
    }
}

fn decode(row: &Row, first: usize) -> Result<StandingBinding, DatabaseError> {
    let standing: String = row.get(first)?;
    let home: String = row.get(first + 1)?;
    Ok(StandingBinding {
        standing: standing.parse()?,
        home: home.parse()?,
    })
}

fn unreadable(error: impl std::fmt::Display) -> DatabaseError {
    DatabaseError::QueryFailed(format!("visitor standing: {error}"))
}

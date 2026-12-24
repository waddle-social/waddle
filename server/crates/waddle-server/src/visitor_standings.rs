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

pub(crate) mod changes;
mod store;

pub use store::{BoundRoom, BoundStanding, StandingBinding, VisitorStandingStore};

//! Admission policy for turso's per-connection prepared-statement cache.
//!
//! `turso::Connection::prepare_cached` keeps every program it is given in an
//! unbounded map keyed by the SQL text, so the owner thread must decide which
//! statements reach it. Waddle also builds SQL dynamically (`IN` lists,
//! `format!`-built statements), and caching those would grow the map without
//! limit.
//!
//! Policy, per connection (the writer and each reader own a separate cache):
//!
//! - Only row DML, transaction control and `WITH`/`SELECT` text is cached.
//!   DDL, `PRAGMA` and anything unrecognised always takes a plain `prepare`,
//!   so schema-changing statements are never replayed from a cached program.
//! - Cache keys carry the tenant's schema epoch. turso 0.8.4 reuses a cached
//!   program across DDL on the same connection (a cached `SELECT *` keeps its
//!   old column list) and can fail the first run on another connection, and
//!   it has no way to evict an entry. The epoch therefore moves whenever any
//!   connection of the tenant may have changed the schema, and from then on
//!   statements are cached under epoch-suffixed text (a trailing SQL
//!   comment), so stale programs are never looked up. Orphaned entries stay
//!   in turso's map, which bounds growth by allowing at most
//!   [`MAX_GENERATIONS`] epochs per connection; after that the connection
//!   stops caching. Schema changes only happen at open (migrations), so a
//!   live tenant normally has one or two generations.
//! - SQL longer than [`MAX_SQL_LEN`] is never cached.
//! - A statement is admitted the second time it is seen, so one-off dynamic
//!   SQL never enters the cache. First sightings are remembered by 64-bit hash
//!   in a set of [`SEEN_CAP`] entries that is cleared when full.
//! - At most [`MAX_CACHED`] distinct statements are admitted; further
//!   statements are prepared uncached. The bound is exact: only admitted SQL
//!   text is ever passed to `prepare_cached`.
//!
//! Each `prepare_cached` call still returns a fresh statement over the shared
//! compiled program, so an un-drained result set, an error or a rollback
//! cannot leave state behind in a later execution. turso re-prepares a cached
//! program itself when the schema or a tracked connection setting changed.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

/// Most distinct statements admitted to one connection's cache per epoch.
pub(crate) const MAX_CACHED: usize = 256;
/// Most schema epochs one connection caches under before it stops caching.
pub(crate) const MAX_GENERATIONS: u32 = 8;
/// First-sighting hashes remembered before the set is reset.
const SEEN_CAP: usize = 1024;
/// Longest SQL text that is eligible for caching, in bytes.
pub(crate) const MAX_SQL_LEN: usize = 4096;

#[derive(Default)]
pub(crate) struct StmtAdmission {
    epoch: u64,
    generations: u32,
    seen: HashSet<u64>,
    admitted: HashSet<Box<str>>,
}

/// Whether the statement's first keyword is `word` (ASCII case-insensitive).
pub(crate) fn head_is(sql: &str, word: &str) -> bool {
    let sql = sql.trim_start();
    sql.get(..word.len())
        .is_some_and(|h| h.eq_ignore_ascii_case(word))
        && !sql[word.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
}

/// Leading keywords whose compiled programs may be reused.
pub(crate) fn cacheable_head(sql: &str) -> bool {
    [
        "SELECT", "VALUES", "WITH", "INSERT", "UPDATE", "DELETE", "REPLACE", "BEGIN", "COMMIT",
        "END", "ROLLBACK",
    ]
    .iter()
    .any(|kw| head_is(sql, kw))
}

impl StmtAdmission {
    /// The text to pass to `prepare_cached` for `sql` at schema `epoch`, or
    /// `None` when the statement must be prepared uncached.
    pub(crate) fn admit<'a>(&mut self, sql: &'a str, epoch: u64) -> Option<Cow<'a, str>> {
        if sql.len() > MAX_SQL_LEN || !cacheable_head(sql) {
            return None;
        }
        if epoch != self.epoch {
            self.epoch = epoch;
            self.generations = self.generations.saturating_add(1);
            self.seen.clear();
            self.admitted.clear();
        }
        if self.generations > MAX_GENERATIONS {
            return None;
        }
        let key = |sql: &'a str| -> Cow<'a, str> {
            if epoch == 0 {
                Cow::Borrowed(sql)
            } else {
                Cow::Owned(format!("{sql} /* schema epoch {epoch} */"))
            }
        };
        if self.admitted.contains(sql) {
            return Some(key(sql));
        }
        if self.admitted.len() >= MAX_CACHED {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        sql.hash(&mut hasher);
        let hash = hasher.finish();
        if self.seen.remove(&hash) {
            self.admitted.insert(sql.into());
            return Some(key(sql));
        }
        if self.seen.len() >= SEEN_CAP {
            self.seen.clear();
        }
        self.seen.insert(hash);
        None
    }

    #[cfg(test)]
    pub(crate) fn admitted_len(&self) -> usize {
        self.admitted.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_text_is_admitted_on_its_second_sighting() {
        let mut a = StmtAdmission::default();
        assert!(a.admit("SELECT 1", 0).is_none());
        assert_eq!(a.admit("SELECT 1", 0).as_deref(), Some("SELECT 1"));
        assert_eq!(a.admit("SELECT 1", 0).as_deref(), Some("SELECT 1"));
    }

    #[test]
    fn ddl_pragma_and_long_sql_never_cached() {
        let mut a = StmtAdmission::default();
        for sql in [
            "CREATE TABLE t(x)",
            "ALTER TABLE t ADD y",
            "PRAGMA cache_size",
        ] {
            for _ in 0..3 {
                assert!(a.admit(sql, 0).is_none(), "{sql}");
            }
        }
        let long = format!("SELECT '{}'", "x".repeat(MAX_SQL_LEN));
        for _ in 0..3 {
            assert!(a.admit(&long, 0).is_none());
        }
    }

    #[test]
    fn keyword_match_is_whole_word() {
        assert!(head_is("  select 1", "SELECT"));
        assert!(!head_is("SELECTED 1", "SELECT"));
        assert!(!cacheable_head("ENDING"));
        assert!(!cacheable_head("é"));
    }

    #[test]
    fn bound_holds_for_many_distinct_statements() {
        let mut a = StmtAdmission::default();
        for i in 0..(MAX_CACHED * 4) {
            let sql = format!("SELECT {i}");
            a.admit(&sql, 0);
            a.admit(&sql, 0);
        }
        assert_eq!(a.admitted_len(), MAX_CACHED);
        assert!(a.admit("SELECT 'new'", 0).is_none());
        assert!(a.admit("SELECT 'new'", 0).is_none());
        assert!(
            a.admit("SELECT 0", 0).is_some(),
            "admitted text stays cached"
        );
    }

    #[test]
    fn one_off_statements_are_not_admitted() {
        let mut a = StmtAdmission::default();
        for i in 0..5000 {
            assert!(a.admit(&format!("SELECT {i}"), 0).is_none());
        }
        assert_eq!(a.admitted_len(), 0);
    }

    #[test]
    fn a_new_epoch_changes_the_key_and_the_generation_count_is_bounded() {
        let mut a = StmtAdmission::default();
        a.admit("SELECT 1", 0);
        assert_eq!(a.admit("SELECT 1", 0).as_deref(), Some("SELECT 1"));
        a.admit("SELECT 1", 1);
        let key = a.admit("SELECT 1", 1).expect("admitted in epoch 1");
        assert_ne!(key, "SELECT 1");
        let mut keys = HashSet::new();
        for epoch in 2..100 {
            a.admit("SELECT 1", epoch);
            if let Some(k) = a.admit("SELECT 1", epoch) {
                keys.insert(k.into_owned());
            }
        }
        assert!(
            keys.len() <= MAX_GENERATIONS as usize,
            "at most {MAX_GENERATIONS} distinct keys, got {}",
            keys.len()
        );
    }
}

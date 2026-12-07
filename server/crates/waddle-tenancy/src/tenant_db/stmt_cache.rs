//! Per-connection cache of prepared statements for the tenant owner threads.
//!
//! Preparing a statement (parse and translate) dominated the writer's CPU, so
//! each owner thread keeps the statements it has run before and runs them
//! again. The cache is ours rather than `turso::Connection::prepare_cached`
//! because that one keeps every program it is given in an unbounded map and
//! offers no way to drop an entry, so it cannot follow a schema change.
//!
//! # Structure
//!
//! Each connection (the writer and every reader) owns one [`StmtCache`]: a
//! bounded LRU of idle, already-prepared `turso::Statement` objects keyed by
//! SQL text. A statement is *checked out* for one execution and *checked in*
//! afterwards, so an entry is never in use twice and the cache never holds a
//! statement that is mid-execution.
//!
//! - Only row DML, queries and transaction control (including savepoints)
//!   are cached. DDL, `PRAGMA` and anything unrecognised is prepared fresh.
//!   SQL longer than [`MAX_SQL_LEN`] is never cached.
//! - A statement is admitted the second time it is seen, so one-off dynamic
//!   SQL (`IN` lists, `format!`-built text) never displaces a hot statement.
//!   First sightings are remembered by 64-bit hash in a set of [`SEEN_CAP`]
//!   entries that is cleared when full; a clear only delays admission.
//! - At most [`MAX_CACHED`] statements are kept. Past that the least recently
//!   used one is dropped, which frees its program; nothing is ever orphaned,
//!   and there is no point at which a connection stops caching.
//!
//! # Soundness of reuse (turso 0.8.4)
//!
//! A statement is returned to the cache only after it ran to completion
//! without error and was explicitly `reset()` (which also clears its
//! bindings). An error, an un-drained result set or a rolled-back transaction
//! therefore never leaves state behind: that statement is dropped, exactly as
//! before this cache existed, and the next sighting re-admits the SQL at once
//! because its hash is already in the seen set. `turso::Statement::query` and
//! `execute` reset before binding, and a statement whose connection settings
//! changed re-prepares itself on its first step.
//!
//! # Schema changes
//!
//! A statement keeps the program it was compiled with and, in turso 0.8.4,
//! only discovers a schema change by failing its first step and recompiling.
//! The column list it reports before that step is the old one, so a cached
//! `SELECT *` can be wrong for one execution. The cache is therefore flushed
//! whenever the tenant's schema epoch moves. The epoch is moved by the worker
//! only when the database's schema cookie (`PRAGMA schema_version`) actually
//! changed; see `worker.rs`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Most statements one connection keeps.
pub(crate) const MAX_CACHED: usize = 256;
/// First-sighting hashes remembered before the set is reset.
const SEEN_CAP: usize = 1024;
/// Longest SQL text that is eligible for caching, in bytes.
pub(crate) const MAX_SQL_LEN: usize = 4096;

/// What a statement does to the schema and to the connection's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StmtClass {
    /// Row DML or a query.
    Query,
    /// `BEGIN`, `COMMIT`, `END`, `ROLLBACK` (also `TO`), `SAVEPOINT`, `RELEASE`.
    TxControl,
    /// `PRAGMA`. None of the pragmas Waddle runs moves the schema cookie.
    Pragma,
    /// Anything else: DDL, `ANALYZE`, `ATTACH`, unrecognised text. It may
    /// change the schema; the worker asks the database whether it did.
    Other,
}

/// Whether the statement's first keyword is `word` (ASCII case-insensitive).
pub(crate) fn head_is(sql: &str, word: &str) -> bool {
    let sql = sql.trim_start();
    sql.get(..word.len())
        .is_some_and(|h| h.eq_ignore_ascii_case(word))
        && !sql[word.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn classify(sql: &str) -> StmtClass {
    let any = |words: &[&str]| words.iter().any(|kw| head_is(sql, kw));
    if any(&[
        "SELECT", "VALUES", "WITH", "INSERT", "UPDATE", "DELETE", "REPLACE",
    ]) {
        StmtClass::Query
    } else if any(&["BEGIN", "COMMIT", "END", "ROLLBACK", "SAVEPOINT", "RELEASE"]) {
        StmtClass::TxControl
    } else if head_is(sql, "PRAGMA") {
        StmtClass::Pragma
    } else {
        StmtClass::Other
    }
}

/// Statements whose programs may be reused.
fn cacheable(sql: &str) -> bool {
    sql.len() <= MAX_SQL_LEN && matches!(classify(sql), StmtClass::Query | StmtClass::TxControl)
}

/// Counters accumulated by one connection since its last flush.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Prepares served from the cache.
    pub(crate) hits: u64,
    /// Prepares of an admitted statement that was not cached (first admission,
    /// after an eviction, after a flush or after a failed run).
    pub(crate) fills: u64,
    /// Uncached prepares of an eligible statement seen for the first time.
    pub(crate) first_use: u64,
    /// Uncached prepares of DDL, `PRAGMA`, unrecognised or over-long SQL.
    pub(crate) ineligible: u64,
    /// Statements dropped to stay within [`MAX_CACHED`].
    pub(crate) evictions: u64,
    /// Times the cache was flushed because the schema epoch moved.
    pub(crate) clears: u64,
    /// Schema epoch moves this connection made (writer only).
    pub(crate) epoch_changes: u64,
}

impl Counts {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How the owner should obtain a statement for one execution.
pub(crate) enum Checkout<S> {
    /// An idle cached statement, to run and check back in.
    Hit(S),
    /// Prepare it, run it, and check it in.
    Admit,
    /// Prepare it, run it, drop it.
    Skip,
}

struct Entry<S> {
    stmt: S,
    used: u64,
}

pub(crate) struct StmtCache<S> {
    epoch: u64,
    tick: u64,
    live: HashMap<Box<str>, Entry<S>>,
    seen: HashSet<u64>,
    counts: Counts,
    evictions_total: u64,
    epoch_changes_total: u64,
}

impl<S> Default for StmtCache<S> {
    fn default() -> Self {
        Self {
            epoch: 0,
            tick: 0,
            live: HashMap::new(),
            seen: HashSet::new(),
            counts: Counts::default(),
            evictions_total: 0,
            epoch_changes_total: 0,
        }
    }
}

fn hash_of(sql: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    sql.hash(&mut hasher);
    hasher.finish()
}

impl<S> StmtCache<S> {
    /// Take the statement for `sql` at schema `epoch`, flushing the cache first
    /// if the epoch moved since the last call.
    pub(crate) fn checkout(&mut self, sql: &str, epoch: u64) -> Checkout<S> {
        if epoch != self.epoch {
            self.epoch = epoch;
            if !self.live.is_empty() {
                self.live.clear();
                self.counts.clears += 1;
            }
        }
        if !cacheable(sql) {
            self.counts.ineligible += 1;
            return Checkout::Skip;
        }
        if let Some(entry) = self.live.remove(sql) {
            self.counts.hits += 1;
            return Checkout::Hit(entry.stmt);
        }
        let hash = hash_of(sql);
        if self.seen.contains(&hash) {
            self.counts.fills += 1;
            return Checkout::Admit;
        }
        if self.seen.len() >= SEEN_CAP {
            self.seen.clear();
        }
        self.seen.insert(hash);
        self.counts.first_use += 1;
        Checkout::Skip
    }

    /// Return a statement that completed cleanly and was reset. `epoch` is the
    /// epoch it was checked out at; a statement that outlived an epoch move is
    /// dropped instead.
    pub(crate) fn checkin(&mut self, sql: &str, stmt: S, epoch: u64) {
        if epoch != self.epoch {
            return;
        }
        if self.live.len() >= MAX_CACHED && !self.live.contains_key(sql) {
            let oldest = self
                .live
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest {
                self.live.remove(&key);
                self.counts.evictions += 1;
                self.evictions_total += 1;
            }
        }
        self.tick += 1;
        self.live.insert(
            sql.into(),
            Entry {
                stmt,
                used: self.tick,
            },
        );
    }

    /// A schema epoch move this connection caused.
    pub(crate) fn note_epoch_change(&mut self) {
        self.counts.epoch_changes += 1;
        self.epoch_changes_total += 1;
    }

    /// Counters since the last call.
    pub(crate) fn take_counts(&mut self) -> Counts {
        std::mem::take(&mut self.counts)
    }

    pub(crate) fn evictions_total(&self) -> u64 {
        self.evictions_total
    }

    pub(crate) fn epoch_changes_total(&self) -> u64 {
        self.epoch_changes_total
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.live.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `sql` through the cache the way the worker does, with a counter as
    /// the "statement".
    fn run(cache: &mut StmtCache<u32>, sql: &str, epoch: u64) -> bool {
        match cache.checkout(sql, epoch) {
            Checkout::Hit(s) => {
                cache.checkin(sql, s, epoch);
                true
            }
            Checkout::Admit => {
                cache.checkin(sql, 1, epoch);
                false
            }
            Checkout::Skip => false,
        }
    }

    #[test]
    fn a_statement_is_cached_from_its_second_sighting() {
        let mut c = StmtCache::default();
        assert!(!run(&mut c, "SELECT 1", 0));
        assert!(!run(&mut c, "SELECT 1", 0), "second sighting fills");
        assert!(run(&mut c, "SELECT 1", 0));
        assert!(run(&mut c, "SELECT 1", 0));
        let n = c.take_counts();
        assert_eq!((n.first_use, n.fills, n.hits), (1, 1, 2));
    }

    #[test]
    fn savepoints_and_transaction_control_are_cacheable() {
        for sql in [
            "SAVEPOINT waddle_source_alias_candidate",
            "ROLLBACK TO SAVEPOINT waddle_source_alias_candidate",
            "RELEASE SAVEPOINT waddle_source_alias_candidate",
            "BEGIN IMMEDIATE",
            "COMMIT",
        ] {
            let mut c = StmtCache::default();
            run(&mut c, sql, 0);
            run(&mut c, sql, 0);
            assert!(run(&mut c, sql, 0), "{sql}");
        }
    }

    #[test]
    fn ddl_pragma_and_long_sql_never_cached() {
        let mut c = StmtCache::<u32>::default();
        let long = format!("SELECT '{}'", "x".repeat(MAX_SQL_LEN));
        for sql in [
            "CREATE TABLE t(x)",
            "CREATE TABLE IF NOT EXISTS t(x)",
            "ALTER TABLE t ADD y",
            "PRAGMA cache_size",
            long.as_str(),
        ] {
            for _ in 0..3 {
                assert!(!run(&mut c, sql, 0), "{sql}");
            }
        }
        assert_eq!(c.len(), 0);
        assert_eq!(c.take_counts().ineligible, 15);
    }

    #[test]
    fn classification() {
        assert_eq!(classify("  select 1"), StmtClass::Query);
        assert_eq!(
            classify("WITH x AS (SELECT 1) SELECT * FROM x"),
            StmtClass::Query
        );
        assert_eq!(classify("ROLLBACK TO SAVEPOINT a"), StmtClass::TxControl);
        assert_eq!(classify("release a"), StmtClass::TxControl);
        assert_eq!(classify("PRAGMA table_info(t)"), StmtClass::Pragma);
        assert_eq!(
            classify("CREATE INDEX IF NOT EXISTS i ON t(a)"),
            StmtClass::Other
        );
        assert_eq!(classify("SELECTED 1"), StmtClass::Other);
        assert_eq!(classify("ENDING"), StmtClass::Other);
        assert_eq!(classify("é"), StmtClass::Other);
        assert_eq!(classify("/* c */ SELECT 1"), StmtClass::Other);
    }

    #[test]
    fn lru_evicts_the_least_recently_used_and_never_exceeds_the_bound() {
        let mut c = StmtCache::default();
        for i in 0..MAX_CACHED {
            let sql = format!("SELECT {i}");
            run(&mut c, &sql, 0);
            run(&mut c, &sql, 0);
        }
        assert_eq!(c.len(), MAX_CACHED);
        // Touch 0 so that 1 is now the oldest.
        assert!(run(&mut c, "SELECT 0", 0));
        run(&mut c, "SELECT 'new'", 0);
        run(&mut c, "SELECT 'new'", 0);
        assert_eq!(c.len(), MAX_CACHED);
        assert!(run(&mut c, "SELECT 0", 0), "recently used entry survives");
        assert!(!run(&mut c, "SELECT 1", 0), "the oldest was evicted");
        assert_eq!(c.take_counts().evictions, 2);
        // Churn far beyond the bound; the cache still serves what it holds.
        for i in 0..(MAX_CACHED * 8) {
            let sql = format!("SELECT 'c{i}'");
            run(&mut c, &sql, 0);
            run(&mut c, &sql, 0);
            assert!(c.len() <= MAX_CACHED);
        }
    }

    #[test]
    fn one_off_statements_are_not_admitted() {
        let mut c = StmtCache::<u32>::default();
        for i in 0..5000 {
            assert!(!run(&mut c, &format!("SELECT {i}"), 0));
        }
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn a_new_epoch_flushes_and_statements_refill_at_once() {
        let mut c = StmtCache::default();
        run(&mut c, "SELECT 1", 0);
        run(&mut c, "SELECT 1", 0);
        assert!(run(&mut c, "SELECT 1", 0));
        // The epoch moves: the old statement is gone, but the SQL is still
        // known, so the very next use refills instead of waiting two uses.
        assert!(!run(&mut c, "SELECT 1", 1));
        assert!(run(&mut c, "SELECT 1", 1));
        // 100 epochs later the cache still works; nothing disables it.
        for epoch in 2..102 {
            run(&mut c, "SELECT 1", epoch);
            run(&mut c, "SELECT 1", epoch);
            assert!(run(&mut c, "SELECT 1", epoch));
        }
        assert!(c.take_counts().clears >= 100);
    }

    #[test]
    fn a_statement_checked_out_before_an_epoch_move_is_not_returned() {
        let mut c = StmtCache::default();
        run(&mut c, "SELECT 1", 0);
        run(&mut c, "SELECT 1", 0);
        let Checkout::Hit(s) = c.checkout("SELECT 1", 0) else {
            panic!("hit");
        };
        // Another checkout observes the new epoch while `s` is out.
        c.checkout("SELECT 2", 1);
        c.checkin("SELECT 1", s, 0);
        assert_eq!(c.len(), 0);
    }
}

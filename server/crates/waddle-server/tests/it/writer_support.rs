//! The writer transactions one effect ran, read from the writer metrics.
use waddle_xmpp::telemetry::test_support::MetricsTestGuard;

/// The write transactions an effect ran at one call site, with outcome counts.
pub struct WriterTransactions {
    pub commits: u64,
    pub rollbacks: u64,
    pub statements: f64,
}

/// The transactions labelled with the call site that contains `fragment`.
/// The effect's transactions must all carry one call site.
pub fn writer_transactions(guard: &MetricsTestGuard, fragment: &str) -> WriterTransactions {
    let sites = guard.writer_sites(fragment);
    assert_eq!(
        sites.len(),
        1,
        "the effect's writer transactions are labelled with one call site: {sites:?}"
    );
    let site = sites[0].as_str();
    let count = |outcome: &str| {
        guard
            .histogram_count(
                "waddle.db.writer.hold",
                &[("site", site), ("outcome", outcome)],
            )
            .unwrap_or(0)
    };
    WriterTransactions {
        commits: count("commit"),
        rollbacks: count("rollback"),
        statements: guard.writer_statements(site).expect("statements"),
    }
}

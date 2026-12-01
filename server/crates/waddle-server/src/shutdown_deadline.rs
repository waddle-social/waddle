//! One enclosing graceful-shutdown deadline (#2046 W1.10).
//!
//! SIGTERM establishes one budget for HTTP/Q6 and the process's own
//! teardown. The shutdown path derives stage limits from it, in this order:
//!
//! 1. connection drain (at most half of `drain`) and the Q6 SM drain, both
//!    inside `drain` (`WADDLE_DRAIN_TIMEOUT_SECS`);
//! 2. a tail reserved after the drain: [`SHUTDOWN_RETIRE_BUDGET`] for
//!    identity retirement, then [`SHUTDOWN_TERMINAL_SWEEP_BUDGET`] for the
//!    local terminal sweep.
//!
//! The enclosing total is the drain plus both tail terms. The tail terms are
//! reservations, not individual stage caps.
//!
//! This deadline bounds those waits, not physical process exit: telemetry
//! shutdown and runtime teardown follow them.
//!
//! The Helm chart's `terminationGracePeriodSeconds` floor
//! (`charts/waddle-server/templates/validations.yaml`) is
//! `preStopSleepSeconds` + the same terms + a kill margin; its
//! `$retireBudget` and `$terminalSweepBudget` mirror the two constants
//! below, and `scripts/test_chart_shutdown_budget.py` checks they agree.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::time::Instant;

/// Reserved for identity retirement after the drains. Chart mirror: `$retireBudget` in `validations.yaml`.
pub const SHUTDOWN_RETIRE_BUDGET: Duration = Duration::from_secs(5);

/// Reserved for the local terminal sweep after retirement. Chart mirror: `$terminalSweepBudget` in
/// `validations.yaml`.
pub const SHUTDOWN_TERMINAL_SWEEP_BUDGET: Duration = Duration::from_secs(2);

/// The configured per-stage budgets that add up to the enclosing deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownBudget {
    drain: Duration,
}

impl ShutdownBudget {
    /// `drain` bounds the connection drain plus the Q6 SM drain.
    pub fn new(drain: Duration) -> Self {
        Self { drain }
    }

    pub fn drain(&self) -> Duration {
        self.drain
    }

    /// Time reserved after the drain phase for retirement and the terminal
    /// sweep.
    pub fn tail(&self) -> Duration {
        SHUTDOWN_RETIRE_BUDGET + SHUTDOWN_TERMINAL_SWEEP_BUDGET
    }

    /// The enclosing budget from SIGTERM to the end of the last stage.
    pub fn total(&self) -> Duration {
        self.drain + self.tail()
    }
}

/// The process-wide shutdown deadline. Clones share one start instant.
///
/// Nothing here starts the clock implicitly: only [`Self::start`] latches
/// it (the first caller wins), and every stage computation lives on the
/// [`StartedShutdown`] it returns. Code that may run before SIGTERM reads
/// [`Self::started`], which never latches.
#[derive(Debug, Clone)]
pub struct ShutdownDeadline {
    budget: ShutdownBudget,
    started: Arc<OnceLock<Instant>>,
}

impl ShutdownDeadline {
    pub fn new(budget: ShutdownBudget) -> Self {
        Self {
            budget,
            started: Arc::new(OnceLock::new()),
        }
    }

    pub fn budget(&self) -> ShutdownBudget {
        self.budget
    }

    /// Latch the shutdown start (first caller wins). Call only once the
    /// process stop token has fired.
    pub fn start(&self) -> StartedShutdown {
        StartedShutdown {
            budget: self.budget,
            start: *self.started.get_or_init(Instant::now),
        }
    }

    /// The shutdown already in progress, if any. Never latches.
    pub fn started(&self) -> Option<StartedShutdown> {
        self.started.get().map(|start| StartedShutdown {
            budget: self.budget,
            start: *start,
        })
    }
}

/// A shutdown that has begun: the latched start plus the stage budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartedShutdown {
    budget: ShutdownBudget,
    start: Instant,
}

impl StartedShutdown {
    pub fn start(&self) -> Instant {
        self.start
    }

    pub fn budget(&self) -> ShutdownBudget {
        self.budget
    }

    /// The enclosing deadline.
    pub fn deadline(&self) -> Instant {
        self.start + self.budget.total()
    }

    /// End of the connection + Q6 SM drain stage.
    pub fn drain_deadline(&self) -> Instant {
        self.start + self.budget.drain
    }

    /// Time left until the enclosing deadline.
    pub fn remaining(&self) -> Duration {
        self.deadline().saturating_duration_since(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deadline(drain_secs: u64) -> ShutdownDeadline {
        ShutdownDeadline::new(ShutdownBudget::new(Duration::from_secs(drain_secs)))
    }

    #[test]
    fn total_adds_every_stage() {
        // Chart defaults: drain 30 s, retire 5 s, terminal sweep 2 s.
        // preStop 5 s + 37 s + kill margin 5 s = 47 s.
        assert_eq!(deadline(30).budget().total(), Duration::from_secs(37));
    }

    #[tokio::test(start_paused = true)]
    async fn first_observer_latches_the_shared_start() {
        let deadline = deadline(30);
        let clone = deadline.clone();
        let _ = deadline.budget().total();
        assert_eq!(deadline.started(), None, "reading the budget never latches");
        let started = clone.start();
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(deadline.started(), Some(started));
        assert_eq!(deadline.start(), started);
        assert_eq!(
            started.deadline(),
            started.start() + Duration::from_secs(37)
        );
        assert_eq!(started.remaining(), Duration::from_secs(34));
    }
}

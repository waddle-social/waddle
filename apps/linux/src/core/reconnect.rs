//! Per-account XMPP reconnection state machine.
//!
//! Policy:
//! - Jittered exponential backoff from 1s up to 60s.
//! - 15s connect attempt budget.
//! - Immediate retry when the window regains focus or network returns.
//! - 60s slow probe while offline.

use std::time::{Duration, Instant};

const BASE_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
pub const CONNECT_BUDGET: Duration = Duration::from_secs(15);
const OFFLINE_PROBE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Disconnected,
    Connecting,
    Connected,
    WaitingRetry,
    Offline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectAction {
    None,
    ConnectNow { attempt: u32 },
    ScheduleTimer { delay: Duration, attempt: u32 },
}

#[derive(Debug)]
pub struct ReconnectController {
    state: LinkState,
    attempt: u32,
    network_available: bool,
    last_attempt_at: Option<Instant>,
}

impl Default for ReconnectController {
    fn default() -> Self {
        Self::new()
    }
}

impl ReconnectController {
    pub fn new() -> Self {
        Self {
            state: LinkState::Disconnected,
            attempt: 0,
            network_available: true,
            last_attempt_at: None,
        }
    }

    pub fn state(&self) -> LinkState {
        self.state
    }

    pub fn begin_connect(&mut self) -> ReconnectAction {
        if self.state == LinkState::Connected || self.state == LinkState::Connecting {
            return ReconnectAction::None;
        }
        self.attempt = self.attempt.saturating_add(1);
        self.state = LinkState::Connecting;
        self.last_attempt_at = Some(Instant::now());
        ReconnectAction::ConnectNow {
            attempt: self.attempt,
        }
    }

    pub fn on_connected(&mut self) {
        self.state = LinkState::Connected;
        self.attempt = 0;
    }

    pub fn on_disconnected(&mut self, jitter_seed: u64) -> ReconnectAction {
        if !self.network_available {
            self.state = LinkState::Offline;
            return ReconnectAction::ScheduleTimer {
                delay: OFFLINE_PROBE,
                attempt: self.attempt,
            };
        }
        self.state = LinkState::WaitingRetry;
        let delay = backoff_delay(self.attempt, jitter_seed);
        ReconnectAction::ScheduleTimer {
            delay,
            attempt: self.attempt,
        }
    }

    pub fn on_network_changed(&mut self, available: bool) -> ReconnectAction {
        let was_available = self.network_available;
        self.network_available = available;
        if !available {
            if self.state != LinkState::Connected && self.state != LinkState::Connecting {
                self.state = LinkState::Offline;
                return ReconnectAction::ScheduleTimer {
                    delay: OFFLINE_PROBE,
                    attempt: self.attempt,
                };
            }
            return ReconnectAction::None;
        }
        if !was_available
            && self.state != LinkState::Connected
            && self.state != LinkState::Connecting
        {
            self.attempt = 0;
            return self.begin_connect();
        }
        ReconnectAction::None
    }

    pub fn on_window_focused(&mut self) -> ReconnectAction {
        if matches!(self.state, LinkState::WaitingRetry | LinkState::Offline) {
            return self.begin_connect();
        }
        ReconnectAction::None
    }

    pub fn on_manual_reconnect(&mut self) -> ReconnectAction {
        if self.state == LinkState::Connected {
            return ReconnectAction::None;
        }
        self.attempt = 0;
        self.state = LinkState::Disconnected;
        self.begin_connect()
    }

    pub fn reset(&mut self) {
        self.state = LinkState::Disconnected;
        self.attempt = 0;
        self.last_attempt_at = None;
    }
}

pub fn backoff_delay(attempt: u32, jitter_seed: u64) -> Duration {
    let shift = attempt.saturating_sub(1).min(6);
    let base_ms = BASE_BACKOFF.as_millis() as u64 * (1u64 << shift);
    let capped_ms = base_ms.min(MAX_BACKOFF.as_millis() as u64);
    // ±20% deterministic jitter from caller-supplied seed.
    let spread = (capped_ms / 5).max(1);
    let offset = jitter_seed % (spread * 2);
    let jittered = capped_ms
        .saturating_sub(spread)
        .saturating_add(offset)
        .clamp(
            BASE_BACKOFF.as_millis() as u64,
            MAX_BACKOFF.as_millis() as u64,
        );
    Duration::from_millis(jittered)
}

#[cfg(test)]
mod tests {
    use super::{backoff_delay, LinkState, ReconnectAction, ReconnectController};
    use std::time::Duration;

    #[test]
    fn backoff_is_bounded_between_one_and_sixty_seconds() {
        for attempt in 0..20 {
            for seed in [0, 7, 999_999] {
                let d = backoff_delay(attempt, seed);
                assert!(d >= Duration::from_secs(1));
                assert!(d <= Duration::from_secs(60));
            }
        }
    }

    #[test]
    fn offline_and_focus_transitions_drive_reconnect() {
        let mut rc = ReconnectController::new();
        assert!(matches!(
            rc.begin_connect(),
            ReconnectAction::ConnectNow { attempt: 1 }
        ));
        assert!(matches!(
            rc.on_disconnected(42),
            ReconnectAction::ScheduleTimer { .. }
        ));
        assert_eq!(rc.state(), LinkState::WaitingRetry);

        assert!(matches!(
            rc.on_window_focused(),
            ReconnectAction::ConnectNow { attempt: 2 }
        ));

        assert!(matches!(
            rc.on_network_changed(false),
            ReconnectAction::None
        ));
        let _ = rc.on_disconnected(0);
        assert_eq!(rc.state(), LinkState::Offline);

        assert!(matches!(
            rc.on_network_changed(true),
            ReconnectAction::ConnectNow { attempt: 1 }
        ));
    }
}

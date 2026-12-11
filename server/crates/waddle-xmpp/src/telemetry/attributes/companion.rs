//! Bounded attributes for SFU companion probes. Never label an SFU URL,
//! API key or probe reason.

use super::sealed;
use super::MetricAttribute;
use waddle_sfu::Companion;

/// `sfu` — shared or dedicated to the tenant named by the `tenant` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SfuLabel {
    Shared,
    Dedicated,
}

impl sealed::Sealed for SfuLabel {}
impl MetricAttribute for SfuLabel {
    fn key(&self) -> &'static str {
        "sfu"
    }

    fn value(&self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Dedicated => "dedicated",
        }
    }
}

// `companion` — the closed probe vocabulary used by the SFU bridge.
impl sealed::Sealed for Companion {}

impl MetricAttribute for Companion {
    fn key(&self) -> &'static str {
        "companion"
    }

    fn value(&self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::Recorder => "recorder",
            Self::Captions => "captions",
        }
    }
}

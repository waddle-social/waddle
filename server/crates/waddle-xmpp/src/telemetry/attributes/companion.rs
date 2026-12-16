//! Bounded attributes for SFU companion probes. Never label an SFU URL,
//! API key or probe reason.

use serde::Serialize;
use waddle_sfu::{Companion, MediaAccess};

use super::sealed;
use super::MetricAttribute;

/// `sfu` — shared or dedicated to the tenant named by the `tenant` label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SfuLabel {
    Shared,
    Dedicated,
    /// No SFU has been authenticated.
    Unknown,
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
            Self::Unknown => "unknown",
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
            Self::Recorder => "recorder",
            Self::Captions => "captions",
        }
    }
}

// `media_access` — whether a call participant may publish media or only
// receive it. Two values, so it may sit beside `tenant`.
impl sealed::Sealed for MediaAccess {}

impl MetricAttribute for MediaAccess {
    fn key(&self) -> &'static str {
        "media_access"
    }

    fn value(&self) -> &'static str {
        self.as_str()
    }
}

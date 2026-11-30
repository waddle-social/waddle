//! Display names for federated authors.
//!
//! A person hosted on another server arrives with no identity-provider name
//! stamped by ours, so the client asks the person's own server for it, once,
//! at their bare JID: the XEP-0292 vCard4 node first, then XEP-0054
//! vcard-temp `FN`, then the XEP-0172 PEP nickname node. XEP-0172 forbids
//! stamping `<nick/>` on MUC presence, so presence is never a source.
//!
//! [`RemoteNamePolicy`] decides *whether* a lookup may start. It is pure:
//! time is a caller-supplied millisecond counter, so tests inject a clock and
//! every platform (web, Android, Apple, Linux) mirrors the same rules:
//!
//! * never for the viewer's own domain, rooms, or addresses with no account
//!   localpart (anonymous occupants have no bare JID to ask about);
//! * never when a name is already known (a later stamped name or search
//!   result still wins: it is simply recorded over the fetched one);
//! * one in-flight lookup per JID;
//! * a failed or empty lookup is negative-cached: absent 10 minutes,
//!   transient failure 2 minutes, a refusal (`service-unavailable`,
//!   `forbidden`, any non-`wait`, non-`item-not-found` stanza error) 1 hour;
//! * at most 4 lookups in flight and 20 started per rolling minute.
//!
//! [`resolve_remote_name`] runs the fallback chain over a caller-supplied
//! IQ round trip, so the same code serves the browser and native clients.

use std::collections::{HashMap, VecDeque};
use std::future::Future;

use jid::BareJid;
use minidom::Element;

use crate::error::{ClientError, StanzaError, StanzaErrorType};
use crate::xep::xep0054::{build_fetch_vcard_temp_iq, parse_vcard_temp_full_name};
use crate::xep::xep0172::{build_fetch_nick_iq, parse_pep_nick};
use crate::xep::xep0292::{build_fetch_vcard4_iq, parse_pep_vcard4};

/// Tunables of [`RemoteNamePolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteNamePolicyConfig {
    /// Lookups allowed in flight at once.
    pub max_in_flight: usize,
    /// Lookups allowed to start per [`Self::window_ms`].
    pub max_starts_per_window: usize,
    /// Length of the rolling start window.
    pub window_ms: u64,
    /// How long to remember that a server has no name for a JID.
    pub absent_ttl_ms: u64,
    /// How long to remember a transient failure (timeout, `wait` error).
    pub transient_ttl_ms: u64,
    /// How long to remember a refusal (`forbidden`, `service-unavailable`...).
    pub refused_ttl_ms: u64,
    /// Retry hint while the concurrency cap is reached.
    pub busy_retry_ms: u64,
    /// Bound on remembered JIDs; expired entries go first.
    pub max_tracked: usize,
}

impl Default for RemoteNamePolicyConfig {
    fn default() -> Self {
        Self {
            max_in_flight: 4,
            max_starts_per_window: 20,
            window_ms: 60_000,
            absent_ttl_ms: 10 * 60_000,
            transient_ttl_ms: 2 * 60_000,
            refused_ttl_ms: 60 * 60_000,
            busy_retry_ms: 250,
            max_tracked: 4096,
        }
    }
}

/// What the caller knows about the author it wants a name for.
#[derive(Debug, Clone, Copy)]
pub struct LookupSubject<'a> {
    /// The author's real bare JID.
    pub jid: &'a BareJid,
    /// The viewer's own account domain.
    pub viewer_domain: &'a str,
    /// A display name is already known for `jid`.
    pub name_known: bool,
    /// `jid` is a room (or the room part of an occupant address).
    pub is_room: bool,
}

/// Why no lookup was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The JID has no localpart: a service or the room itself.
    NotAnAccount,
    /// A room, not a person.
    Room,
    /// Hosted on the viewer's own domain: our server stamps those names.
    OwnDomain,
    /// A name is already known.
    NameKnown,
    /// An earlier lookup failed or found nothing and its TTL has not passed.
    NegativeCached {
        /// Millisecond timestamp when a new lookup becomes allowed.
        until_ms: u64,
    },
}

/// The policy's answer to a lookup request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Start the lookup now and report it with [`RemoteNamePolicy::finish`].
    Start,
    /// A lookup for this JID is already running.
    InFlight,
    /// Capacity is exhausted: ask again after `retry_after_ms`.
    Throttled {
        /// Milliseconds to wait before asking again.
        retry_after_ms: u64,
    },
    /// No lookup is needed or allowed.
    Skip(SkipReason),
}

/// How a started lookup ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupOutcome {
    /// A name was found and recorded.
    Found,
    /// Every source answered but none holds a name.
    Absent,
    /// The remote server refused or cannot serve profile reads.
    Refused,
    /// Timeout, disconnect or a temporary (`wait`) stanza error.
    Transient,
}

impl LookupOutcome {
    /// Classify a stanza error answering a profile read.
    #[must_use]
    pub fn from_stanza_error(error: &StanzaError) -> Self {
        if error.condition == "item-not-found" {
            Self::Absent
        } else if error.error_type == StanzaErrorType::Wait {
            Self::Transient
        } else {
            Self::Refused
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Remembered {
    until_ms: u64,
}

/// Pure admission policy for remote display-name lookups.
#[derive(Debug, Clone, Default)]
pub struct RemoteNamePolicy {
    config: RemoteNamePolicyConfig,
    in_flight: HashMap<BareJid, u64>,
    remembered: HashMap<BareJid, Remembered>,
    starts: VecDeque<u64>,
}

impl RemoteNamePolicy {
    /// A policy with `config`.
    #[must_use]
    pub fn new(config: RemoteNamePolicyConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// Lookups currently in flight.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Whether a lookup for `jid` is running.
    #[must_use]
    pub fn is_in_flight(&self, jid: &BareJid) -> bool {
        self.in_flight.contains_key(jid)
    }

    /// Ask whether a lookup for `subject` may start at `now_ms`. On
    /// [`Admission::Start`] the lookup is registered as in flight; the caller
    /// must end it with [`Self::finish`].
    pub fn request(&mut self, subject: LookupSubject<'_>, now_ms: u64) -> Admission {
        if subject.jid.node().is_none() {
            return Admission::Skip(SkipReason::NotAnAccount);
        }
        if subject.is_room {
            return Admission::Skip(SkipReason::Room);
        }
        if same_domain(subject.jid.domain().as_str(), subject.viewer_domain) {
            return Admission::Skip(SkipReason::OwnDomain);
        }
        if subject.name_known {
            return Admission::Skip(SkipReason::NameKnown);
        }
        if let Some(entry) = self.remembered.get(subject.jid) {
            if entry.until_ms > now_ms {
                return Admission::Skip(SkipReason::NegativeCached {
                    until_ms: entry.until_ms,
                });
            }
        }
        if self.in_flight.contains_key(subject.jid) {
            return Admission::InFlight;
        }
        if self.in_flight.len() >= self.config.max_in_flight {
            return Admission::Throttled {
                retry_after_ms: self.config.busy_retry_ms,
            };
        }
        while self
            .starts
            .front()
            .is_some_and(|start| start.saturating_add(self.config.window_ms) <= now_ms)
        {
            self.starts.pop_front();
        }
        if self.starts.len() >= self.config.max_starts_per_window {
            let oldest = self.starts.front().copied().unwrap_or(now_ms);
            return Admission::Throttled {
                retry_after_ms: oldest
                    .saturating_add(self.config.window_ms)
                    .saturating_sub(now_ms)
                    .max(1),
            };
        }
        self.starts.push_back(now_ms);
        self.in_flight.insert(subject.jid.clone(), now_ms);
        Admission::Start
    }

    /// Record how the lookup for `jid` ended and negative-cache it unless a
    /// name was found.
    pub fn finish(&mut self, jid: &BareJid, outcome: LookupOutcome, now_ms: u64) {
        self.in_flight.remove(jid);
        let ttl = match outcome {
            LookupOutcome::Found => {
                self.remembered.remove(jid);
                return;
            }
            LookupOutcome::Absent => self.config.absent_ttl_ms,
            LookupOutcome::Transient => self.config.transient_ttl_ms,
            LookupOutcome::Refused => self.config.refused_ttl_ms,
        };
        if self.remembered.len() >= self.config.max_tracked {
            self.remembered.retain(|_, entry| entry.until_ms > now_ms);
        }
        if self.remembered.len() >= self.config.max_tracked {
            let soonest = self
                .remembered
                .iter()
                .min_by_key(|(_, entry)| entry.until_ms)
                .map(|(key, _)| key.clone());
            if let Some(key) = soonest {
                self.remembered.remove(&key);
            }
        }
        self.remembered.insert(
            jid.clone(),
            Remembered {
                until_ms: now_ms.saturating_add(ttl),
            },
        );
    }

    /// Forget every negative-cache entry and the start history (a new
    /// account or session). In-flight lookups are left to finish.
    pub fn reset(&mut self) {
        self.remembered.clear();
        self.starts.clear();
    }
}

/// Domains compare case-insensitively, ignoring one trailing dot.
fn same_domain(a: &str, b: &str) -> bool {
    fn norm(domain: &str) -> String {
        let lower = domain.trim().to_ascii_lowercase();
        lower.strip_suffix('.').unwrap_or(&lower).to_string()
    }
    norm(a) == norm(b)
}

/// The result of the fallback chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedName {
    /// The name found, if any.
    pub name: Option<String>,
    /// How the lookup ended, for [`RemoteNamePolicy::finish`].
    pub outcome: LookupOutcome,
}

/// Run the fallback chain for `jid` over `send`, one IQ round trip per step:
/// vCard4 `FN`, vcard-temp `FN`, then the PEP nickname. A stanza error or
/// empty answer moves on to the next source; a transport failure stops the
/// chain (the server is unreachable, not unhelpful). When nothing yields a
/// name the outcome is the most severe one seen.
pub async fn resolve_remote_name<F, Fut>(jid: &BareJid, mut send: F) -> ResolvedName
where
    F: FnMut(Element) -> Fut,
    Fut: Future<Output = Result<Element, ClientError>>,
{
    let target = jid.as_str();
    let mut worst = LookupOutcome::Absent;
    for step in 0..3u8 {
        let id = uuid::Uuid::new_v4().to_string();
        let iq = match step {
            0 => build_fetch_vcard4_iq(target, &id),
            1 => build_fetch_vcard_temp_iq(target, &id),
            _ => build_fetch_nick_iq(target, &id),
        };
        match send(iq).await {
            Ok(result) => {
                let name = match step {
                    0 => parse_pep_vcard4(&result).and_then(|vcard| non_blank(vcard.full_name)),
                    1 => parse_vcard_temp_full_name(&result),
                    _ => parse_pep_nick(&result),
                };
                if name.is_some() {
                    return ResolvedName {
                        name,
                        outcome: LookupOutcome::Found,
                    };
                }
            }
            Err(ClientError::StanzaError(error)) => {
                worst = severity_max(worst, LookupOutcome::from_stanza_error(&error));
            }
            Err(_) => {
                return ResolvedName {
                    name: None,
                    outcome: LookupOutcome::Transient,
                };
            }
        }
    }
    ResolvedName {
        name: None,
        outcome: worst,
    }
}

fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn severity_max(a: LookupOutcome, b: LookupOutcome) -> LookupOutcome {
    fn rank(outcome: LookupOutcome) -> u8 {
        match outcome {
            LookupOutcome::Found | LookupOutcome::Absent => 0,
            LookupOutcome::Transient => 1,
            LookupOutcome::Refused => 2,
        }
    }
    if rank(b) > rank(a) {
        b
    } else {
        a
    }
}

#[cfg(test)]
mod tests;

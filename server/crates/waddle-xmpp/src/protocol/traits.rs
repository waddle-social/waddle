//! Handler traits.
//!
//! Every handler method is *synchronous*. Handlers emit
//! [`super::event::OutboundEvent`]s; they never perform I/O, make actor
//! calls, or block on database queries. Work that requires async is modelled
//! via the two-phase flow: a handler emits an outbound event carrying a
//! [`super::event::CallbackId`], the interpreter performs the work, and a
//! response arrives as a follow-up [`super::event::InboundEvent`].

use super::event::{OutboundEvent, StanzaContext};
use super::handlers::jingle::PreparedJingle;
use super::message_context::MessageContext;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::Message;
use xmpp_parsers::presence::Presence;

/// Stable identifier for a registered handler within a
/// [`super::dispatch::StanzaDispatcher`] pipeline.
///
/// Today this is the handler's index in the dispatcher's vec, assigned at
/// registration time. It's stable across the lifetime of one dispatcher
/// instance and is used by [`HandlerOutcome::AwaitCallback`]'s
/// `resume_after` field so the state machine can resume the pipeline at
/// the correct position when an async callback returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HandlerId(pub usize);

/// Outcome of one handler invocation in a pipeline.
///
/// Per Q2(b) of the #229 design grilling, the message and room handler
/// pipelines need three distinct termination shapes — the trait can't
/// just return `Vec<OutboundEvent>` because handlers like
/// `BlockingFilterHandler` (XEP-0191 silent drop) and
/// `RichTargetValidationHandler` (`<item-not-found>` reply) MUST stop
/// later handlers from seeing the stanza, and handlers like
/// `EnrichmentDispatchHandler` MUST park the pipeline pending an
/// async callback.
#[derive(Debug)]
pub enum HandlerOutcome {
    /// The handler emits zero or more events and the pipeline continues
    /// to the next registered handler.
    Continue(Vec<OutboundEvent>),
    /// The handler emits zero or more events and the pipeline terminates
    /// — no later handler runs, and there is no resume.
    ///
    /// Used for XEP-0191 silent-drop on incoming-block, for the
    /// `<not-acceptable>` reply on outgoing-block, and for
    /// `<item-not-found>` on a missing rich-target reference.
    Halt(Vec<OutboundEvent>),
    /// The handler emits zero or more events (typically including a
    /// [`super::event::CallbackId`]-carrying delegation) and the pipeline
    /// pauses immediately after THIS handler. When the matching
    /// [`super::event::InboundEvent`] callback arrives, the state machine
    /// resumes dispatch with the (possibly rewritten) message starting at
    /// the handler immediately after this one. The handler does not need
    /// to know its own [`HandlerId`]; the dispatcher fills in the
    /// `resume_after` value in the resulting
    /// [`super::dispatch::MessageDispatchTermination::Awaiting`].
    AwaitCallback(Vec<OutboundEvent>),
}

impl HandlerOutcome {
    /// Convenience: a `Continue` with no events. Many handlers don't
    /// react to most messages and return this.
    pub fn noop() -> Self {
        HandlerOutcome::Continue(Vec::new())
    }
}

/// Handles a single IQ namespace (e.g. `urn:xmpp:ping`).
///
/// Dispatch is O(1) via [`super::dispatch::StanzaDispatcher`]'s `HashMap`
/// keyed on [`IqHandler::namespace`]. There is deliberately no
/// `matches(&self, iq)` method: dispatch is by namespace only, so there is
/// exactly one handler per IQ payload namespace. If a single XEP needs to
/// branch on element content (e.g. disco#info vs disco#items under different
/// `to` addresses) the handler does that branching internally.
pub trait IqHandler: Send + Sync {
    /// The XML namespace this handler owns.
    ///
    /// Must be constant for the lifetime of the handler — it is used as a
    /// `HashMap` key at registration time.
    fn namespace(&self) -> &'static str;

    /// Process an IQ whose inner-element namespace matched
    /// [`IqHandler::namespace`].
    ///
    /// Implementations must be pure: no I/O, no blocking, no actor sends.
    /// Returning an empty `Vec` is valid and means "silently consumed".
    fn handle(&self, iq: &Iq, ctx: &StanzaContext<'_>) -> Vec<OutboundEvent>;

    /// Durable-call adapters may require an authorized Jingle negotiation
    /// to pause before any SFU provider work. All other IQs finish normally.
    fn handle_for_binding(&self, iq: &Iq, ctx: &StanzaContext<'_>) -> BindingDispatchOutcome {
        BindingDispatchOutcome::Complete(self.handle(iq, ctx))
    }

    /// Capture hangup receipts while the adapter holds the exact route.
    /// The adapter releases all routing guards before waiting for storage.
    fn handle_with_hangup(
        &self,
        iq: &Iq,
        ctx: &StanzaContext<'_>,
        _route: Option<(
            &waddle_sfu::CallId,
            std::sync::Arc<dyn waddle_sfu::SfuService>,
        )>,
        _hangup: &mut super::handlers::jingle::PendingHangup,
    ) -> Vec<OutboundEvent> {
        self.handle(iq, ctx)
    }
}

pub enum BindingDispatchOutcome {
    Complete(Vec<OutboundEvent>),
    Admit(Box<PreparedJingle>),
}

/// Handles message stanzas.
///
/// Unlike [`IqHandler`], message handling is **pipelined**: every
/// registered message handler sees every message in the order they were
/// registered, until one returns [`HandlerOutcome::Halt`] or
/// [`HandlerOutcome::AwaitCallback`]. Each handler decides independently
/// whether to emit outbound events.
///
/// Handlers receive a [`MessageContext`] (richer than the IQ/presence
/// [`StanzaContext`]) so they can read session-bounded state — XEP-0191
/// blocklist, XEP-0280 carbons flag, XEP-0045 occupancy — synchronously,
/// and access the [`super::id_gen::IdGenerator`] for XEP-0359 stamping.
///
/// Implementations must be pure — they never perform I/O directly. Work
/// that requires async (e.g. enrichment, MAM lookup) is expressed via
/// [`HandlerOutcome::AwaitCallback`] paired with a
/// [`super::event::CallbackId`]-carrying outbound event.
pub trait MessageHandler: Send + Sync {
    /// Human-readable identifier, used in logs and for debugging dispatch
    /// order. Not a routing key.
    fn name(&self) -> &'static str;

    /// Process a message stanza.
    ///
    /// Handlers receive `message` as `&mut Message` because canonical
    /// XEP-0359 stanza-id stamping (and a handful of other rewrites such
    /// as XEP-0421 occupant-id stamping) mutate the in-flight message so
    /// that **subsequent** handlers in the same pipeline pass see the
    /// rewritten form. The mutation is per-dispatch only — the state
    /// machine owns the message for the duration of one
    /// `dispatch_message` call and discards it afterward.
    ///
    /// Read-only handlers (e.g. `BlockingFilterHandler`,
    /// `EnrichmentDispatchHandler`) simply don't write to `message`.
    ///
    /// Returning [`HandlerOutcome::noop`] is valid and means "this handler
    /// had nothing to add for this message".
    fn handle(&self, message: &mut Message, ctx: &MessageContext<'_>) -> HandlerOutcome;
}

/// Handles presence stanzas.
///
/// Presence is also pipelined, but a specific concern (e.g. MUC join/leave
/// vs. regular availability) can be expressed by having the handler return
/// early when the stanza doesn't match its shape.
pub trait PresenceHandler: Send + Sync {
    /// Human-readable identifier, used in logs and for debugging dispatch
    /// order.
    fn name(&self) -> &'static str;

    /// Process a presence stanza.
    ///
    /// Returning an empty `Vec` is valid — most presence handlers are
    /// only relevant for a specific subset of stanzas (e.g. the MUC-join
    /// handler only reacts when the stanza carries an
    /// `http://jabber.org/protocol/muc` child element).
    fn handle(&self, presence: &Presence, ctx: &StanzaContext<'_>) -> Vec<OutboundEvent>;
}

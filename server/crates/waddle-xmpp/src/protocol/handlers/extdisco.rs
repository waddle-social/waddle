//! XEP-0215 External Service Discovery (urn:xmpp:extdisco:2).
//!
//! Synchronous handler that issues a fresh TURN credential pair and
//! a STUN entry for the requester, both pointing at the configured
//! LiveKit TURN host. The credentials are time-limited (the TURN
//! username is `<unix_expiry>:<identity>`, the password is an HMAC
//! over the username); entries carry an `expires` attribute so the
//! client can refresh proactively. Also answers `<credentials/>`
//! requests (XEP-0215 "Requesting Credentials").
//!
//! The call mixer answers the same requests through [`answer_for_bound_sfu`],
//! from the SFU the requester's call is bound to.

use std::sync::Arc;

use jid::FullJid;
use minidom::Element;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

use waddle_sfu::{Identity, SfuError, SfuService, TurnCredential, TurnEndpoint};

use crate::protocol::event::{OutboundEvent, StanzaContext};
use crate::protocol::handlers::session_initiate_rate_limit::TurnCredentialRateLimit;
use crate::protocol::traits::IqHandler;
use crate::telemetry::attributes::{CallControlRateLimitedSurface, RequestOutcome};
use crate::xep::xep0215::{
    build_credentials_result_element, build_credentials_service, build_services_result_element,
    build_stun_service_element, build_turn_service, build_turns_service, ServiceKind, NS_EXT_DISCO,
};
use crate::Stanza;

#[derive(Clone)]
pub struct ExtDiscoHandler {
    sfu: Arc<dyn SfuService>,
    turn_credential_rate_limit: Arc<TurnCredentialRateLimit>,
}

impl std::fmt::Debug for ExtDiscoHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtDiscoHandler").finish_non_exhaustive()
    }
}

impl ExtDiscoHandler {
    pub fn new(sfu: Arc<dyn SfuService>) -> Self {
        Self {
            sfu,
            turn_credential_rate_limit: Arc::new(TurnCredentialRateLimit::with_defaults()),
        }
    }

    /// Constructor that shares the caller's TURN credential limiter. The
    /// server passes the one its call mixers also charge.
    pub fn with_turn_credential_rate_limit(
        sfu: Arc<dyn SfuService>,
        turn_credential_rate_limit: Arc<TurnCredentialRateLimit>,
    ) -> Self {
        Self {
            sfu,
            turn_credential_rate_limit,
        }
    }
}

/// Charge the server's TURN budget before processing a relay request.
pub fn charge_turn_request(
    limiter: &TurnCredentialRateLimit,
    requester: &FullJid,
) -> Result<(), Box<StanzaError>> {
    let requester = requester.to_bare();
    if let Err(exceeded) = limiter.check_and_record(&requester) {
        tracing::warn!(jid = %requester, %exceeded, "rate-limit dropped TURN credential request");
        crate::telemetry::call::increment_call_control_rate_limited(
            CallControlRateLimitedSurface::Turn,
        );
        return Err(refusal(
            DefinedCondition::PolicyViolation,
            "TURN credential rate limit exceeded",
        ));
    }
    Ok(())
}

/// Answer for an admitted participant after the caller charged the TURN budget
/// and resolved the SFU bound to their call.
pub fn answer_for_bound_sfu(iq: &Iq, requester: &FullJid, sfu: &dyn SfuService) -> Iq {
    let source = RelaySource {
        sfu,
        requester,
        mint_limiter: None,
    };
    reply(iq, request_query(iq).and_then(|query| source.answer(query)))
}

type Refusal = Box<StanzaError>;

struct RelaySource<'a> {
    sfu: &'a dyn SfuService,
    requester: &'a FullJid,
    /// The server domain only charges when it is about to mint.
    mint_limiter: Option<&'a TurnCredentialRateLimit>,
}

impl RelaySource<'_> {
    fn mint_credential(&self) -> Result<(TurnCredential, TurnEndpoint), Refusal> {
        if let Some(limiter) = self.mint_limiter {
            charge_turn_request(limiter, self.requester)?;
        }
        let identity = Identity::from_jid(self.requester.clone());
        match self.sfu.issue_turn_credentials_with_endpoint(&identity) {
            Ok((cred, Some(endpoint))) => {
                record_turn_credential_outcome(RequestOutcome::Success);
                Ok((cred, endpoint))
            }
            // An SFU that cannot say where its TURN service is has none to
            // offer this requester; there is no deployment-wide relay.
            Ok((_, None)) => {
                record_turn_credential_outcome(RequestOutcome::Failure);
                Err(unavailable())
            }
            Err(e) => {
                record_turn_credential_outcome(RequestOutcome::Failure);
                tracing::error!(
                    user = %self.requester.to_bare(),
                    error = %e,
                    "TURN credential mint failed"
                );
                Err(if matches!(e, SfuError::BindingUnavailable) {
                    unavailable()
                } else {
                    refusal(DefinedCondition::InternalServerError, "internal error")
                })
            }
        }
    }

    fn turn_endpoint(&self) -> Result<TurnEndpoint, Refusal> {
        let identity = Identity::from_jid(self.requester.clone());
        match self.sfu.discover_turn_endpoint(&identity) {
            Ok(Some(endpoint)) => Ok(endpoint),
            Ok(None) | Err(_) => Err(unavailable()),
        }
    }

    fn answer(&self, query: &Element) -> Result<Element, Refusal> {
        match query.name() {
            "services" => self.handle_services(query),
            "credentials" => self.handle_credentials(query),
            _ => Err(unsupported_query()),
        }
    }

    fn handle_services(&self, query: &Element) -> Result<Element, Refusal> {
        let type_filter = query
            .attr("type")
            .map(|value| {
                ServiceKind::parse(value).ok_or_else(|| {
                    refusal(
                        DefinedCondition::BadRequest,
                        &format!("unsupported services type filter: {value}"),
                    )
                })
            })
            .transpose()?;
        let wants = |kind: ServiceKind| type_filter.is_none_or(|filter| filter == kind);

        // Mint only when the reply carries a credential.
        let (cred, endpoint) = if wants(ServiceKind::Turn) || wants(ServiceKind::Turns) {
            let (cred, endpoint) = self.mint_credential()?;
            (Some(cred), endpoint)
        } else {
            (None, self.turn_endpoint()?)
        };

        let host = &endpoint.host;
        let mut services = Vec::with_capacity(3);
        if let Some(cred) = &cred {
            if wants(ServiceKind::Turn) {
                services.push(build_turn_service(host, endpoint.udp_port, cred));
            }
            if wants(ServiceKind::Turns) {
                services.push(build_turns_service(host, endpoint.tls_port, cred));
            }
        }
        if wants(ServiceKind::Stun) {
            services.push(build_stun_service_element(host, endpoint.udp_port));
        }
        Ok(build_services_result_element(
            type_filter.map(ServiceKind::as_str),
            services,
        ))
    }

    /// XEP-0215 "Requesting Credentials": `<credentials/>` carries
    /// `<service/>` children whose `host` and `type` MUST be present
    /// (`port` MAY disambiguate). Services Waddle does not issue
    /// credentials for yield `item-not-found`.
    fn handle_credentials(&self, query: &Element) -> Result<Element, Refusal> {
        let mut requested: Vec<(&str, ServiceKind, Option<u16>)> = Vec::new();
        for child in query.children() {
            if !child.is("service", NS_EXT_DISCO) {
                return Err(refusal(
                    DefinedCondition::BadRequest,
                    "<credentials/> may only contain <service/> children",
                ));
            }
            let (Some(host), Some(type_attr)) = (child.attr("host"), child.attr("type")) else {
                return Err(refusal(
                    DefinedCondition::BadRequest,
                    "<service/> requires 'host' and 'type' attributes",
                ));
            };
            let Some(kind) = ServiceKind::parse(type_attr) else {
                return Err(refusal(
                    DefinedCondition::ItemNotFound,
                    "unknown service type",
                ));
            };
            let port = match child.attr("port").map(str::parse::<u16>) {
                None => None,
                Some(Ok(port)) => Some(port),
                Some(Err(_)) => {
                    return Err(refusal(
                        DefinedCondition::BadRequest,
                        "'port' must be an unsigned short",
                    ));
                }
            };
            requested.push((host, kind, port));
        }
        if requested.is_empty() {
            return Err(refusal(
                DefinedCondition::BadRequest,
                "<credentials/> requires a <service/> child",
            ));
        }

        let endpoint = self.turn_endpoint()?;
        let host = &endpoint.host;
        let offered = [
            (ServiceKind::Turn, endpoint.udp_port),
            (ServiceKind::Turns, endpoint.tls_port),
        ];
        let matched: Vec<(ServiceKind, u16)> = offered
            .into_iter()
            .filter(|(kind, port)| {
                requested.iter().any(|(h, k, p)| {
                    h.eq_ignore_ascii_case(host.as_str())
                        && k == kind
                        && p.is_none_or(|p| p == *port)
                })
            })
            .collect();
        if matched.is_empty() {
            return Err(refusal(
                DefinedCondition::ItemNotFound,
                "no credentials available for the requested service",
            ));
        }

        let (cred, minted_endpoint) = self.mint_credential()?;
        // A manifest may rotate while a client requests credentials for
        // the previous endpoint. Never return a newly signed credential
        // for old service coordinates; the client can refresh discovery.
        if minted_endpoint != endpoint {
            return Err(refusal(
                DefinedCondition::ItemNotFound,
                "requested service changed; refresh service discovery",
            ));
        }
        let services = matched
            .into_iter()
            .map(|(kind, port)| build_credentials_service(kind, host, port, &cred))
            .collect();
        Ok(build_credentials_result_element(services))
    }
}

impl IqHandler for ExtDiscoHandler {
    fn namespace(&self) -> &'static str {
        NS_EXT_DISCO
    }

    fn handle(&self, iq: &Iq, ctx: &StanzaContext<'_>) -> Vec<OutboundEvent> {
        let result = request_query(iq).and_then(|query| {
            // Server-domain discovery uses the tenant's current provider and
            // the connection's calls policy before charging for any mint.
            if matches!(query.name(), "services" | "credentials") {
                if !self.sfu.serves_calls(&ctx.full_jid.to_bare()) {
                    return Err(unavailable());
                }
                if !ctx.calls.enabled {
                    return Err(refusal(
                        DefinedCondition::Forbidden,
                        "calls disabled for tenant",
                    ));
                }
            }
            RelaySource {
                sfu: self.sfu.as_ref(),
                requester: ctx.full_jid,
                mint_limiter: Some(&self.turn_credential_rate_limit),
            }
            .answer(query)
        });
        vec![OutboundEvent::SendStanza(Box::new(Stanza::Iq(Box::new(
            reply(iq, result),
        ))))]
    }
}

fn request_query(iq: &Iq) -> Result<&Element, Refusal> {
    let Iq::Get { payload: query, .. } = iq else {
        return Err(refusal(
            DefinedCondition::BadRequest,
            "extdisco requests must be IQ get",
        ));
    };
    if query.ns() != NS_EXT_DISCO {
        return Err(unsupported_query());
    }
    Ok(query)
}

fn unsupported_query() -> Refusal {
    refusal(
        DefinedCondition::BadRequest,
        "expected <services/> or <credentials/> in urn:xmpp:extdisco:2",
    )
}

fn unavailable() -> Refusal {
    refusal(
        DefinedCondition::ServiceUnavailable,
        "TURN service unavailable",
    )
}

fn reply(iq: &Iq, result: Result<Element, Refusal>) -> Iq {
    let from = iq.to().cloned();
    let to = iq.from().cloned();
    let id = iq.id().to_owned();
    match result {
        Ok(payload) => Iq::Result {
            from,
            to,
            id,
            payload: Some(payload),
        },
        Err(error) => Iq::Error {
            from,
            to,
            id,
            error: *error,
            payload: None,
        },
    }
}

fn record_turn_credential_outcome(outcome: RequestOutcome) {
    crate::counter_add!(
        "waddle.call.turn_credentials",
        "1",
        "TURN credential issuance attempts by outcome.",
        1,
        outcome,
    );
}

fn refusal(cond: DefinedCondition, text: &str) -> Refusal {
    let error_type = if cond == DefinedCondition::Forbidden {
        ErrorType::Auth
    } else {
        ErrorType::Cancel
    };
    Box::new(StanzaError::new(error_type, cond, "en", text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xep::xep0215::TYPE_TURNS;
    use chrono::Duration;
    use jid::FullJid;
    use minidom::Element;
    use waddle_sfu::{
        ApiKey, ApiSecret, LiveKitSfu, SfuConfig, TurnHost, TurnSharedSecret, WebsocketUrl,
    };

    fn fixture_sfu() -> Arc<dyn SfuService> {
        let cfg = SfuConfig {
            api_key: ApiKey::new("APIxxxxxxxx"),
            api_secret: ApiSecret::from_text("api-secret-meets-min-length-32!!")
                .expect("test secret meets min length"),
            webhook_api_key: None,
            webhook_secret: ApiSecret::from_text("api-secret-meets-min-length-32!!")
                .expect("test secret meets min length"),
            ws_url: WebsocketUrl::try_new("wss://livekit.test/".parse().unwrap()).unwrap(),
            turn_host: TurnHost::new("turn.test"),
            turn_tls_port: 443,
            turn_udp_port: 3478,
            turn_shared_secret: TurnSharedSecret::from_text("turn-secret"),
            token_ttl: Duration::seconds(3600),
            turn_ttl: Duration::seconds(3600),
        };
        Arc::new(LiveKitSfu::try_new(cfg).expect("LiveKitSfu init in test"))
    }

    fn test_jid() -> FullJid {
        "alice@waddle.test/desktop".parse().unwrap()
    }

    fn services_get_iq() -> Iq {
        Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "e1".into(),
            payload: Element::builder("services", NS_EXT_DISCO).build(),
        }
    }

    fn ctx<'a>(jid: &'a FullJid) -> StanzaContext<'a> {
        StanzaContext {
            participant_registration: None,
            domain: "waddle.test",
            full_jid: jid,
            occupant_session: None,
            muc_domain: None,
            calls: &waddle_sfu::TenantCallsPolicy::UNRESTRICTED,
            tenant: crate::telemetry::attributes::TenantLabel::UNKNOWN,
            media_capabilities: None,
        }
    }

    #[test]
    fn handler_namespace_is_extdisco() {
        assert_eq!(
            ExtDiscoHandler::new(fixture_sfu()).namespace(),
            NS_EXT_DISCO
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn services_query_returns_turns_and_stun_entries() {
        // Minting bumps the process-wide credential counter; hold the
        // metrics lock so the counter assertions elsewhere stay exact.
        let _metrics = crate::telemetry::test_support::acquire().await;
        let iq = services_get_iq();
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));

        assert_eq!(events.len(), 1);
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!("expected SendStanza")
        };
        let Stanza::Iq(reply) = *stanza else {
            panic!("expected Iq")
        };
        let Iq::Result {
            payload: Some(elem),
            ..
        } = *reply
        else {
            panic!("expected Iq result with payload")
        };
        assert_eq!(elem.name(), "services");
        assert_eq!(elem.ns(), NS_EXT_DISCO);

        let entries: Vec<&Element> = elem.children().filter(|c| c.name() == "service").collect();
        assert_eq!(entries.len(), 3);

        let turn = entries[0];
        assert_eq!(turn.attr("type"), Some("turn"));
        assert_eq!(turn.attr("transport"), Some("udp"));
        assert_eq!(turn.attr("port"), Some("3478"));
        assert!(turn.attr("username").is_some());

        // TLS-protected TURN goes out as `type='turns'`.
        let turns = entries[1];
        assert_eq!(turns.attr("type"), Some(TYPE_TURNS));
        assert_eq!(turns.attr("transport"), Some("tcp"));
        assert_eq!(turns.attr("port"), Some("443"));
        assert!(turns.attr("username").is_some());
        assert!(turns.attr("password").is_some());
        assert!(turns.attr("expires").is_some());

        let stun = entries[2];
        assert_eq!(stun.attr("type"), Some("stun"));
        assert_eq!(stun.attr("transport"), Some("udp"));
        assert_eq!(stun.attr("port"), Some("3478"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn turn_credential_issuance_emits_success_counter() {
        let metrics = crate::telemetry::test_support::acquire().await;
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());

        let events = handler.handle(&services_get_iq(), &ctx(&jid));

        assert_eq!(events.len(), 1);
        assert_eq!(
            metrics.counter_sum("waddle.call.turn_credentials", &[("outcome", "success")]),
            Some(1)
        );
        assert_eq!(
            metrics.metric_unit("waddle.call.turn_credentials"),
            Some("1".to_string())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rate_limited_turn_request_returns_policy_violation_and_counts_rejection() {
        let metrics = crate::telemetry::test_support::acquire().await;
        let jid = test_jid();
        let handler = ExtDiscoHandler::with_turn_credential_rate_limit(
            fixture_sfu(),
            Arc::new(TurnCredentialRateLimit::new(
                1,
                std::time::Duration::from_secs(30),
            )),
        );

        let first = handler.handle(&services_get_iq(), &ctx(&jid));
        assert_eq!(first.len(), 1);

        let second = handler.handle(&services_get_iq(), &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = second.into_iter().next().unwrap() else {
            panic!("expected SendStanza")
        };
        let Stanza::Iq(reply) = *stanza else {
            panic!("expected Iq")
        };
        let Iq::Error { error, .. } = *reply else {
            panic!("expected error reply")
        };
        assert_eq!(error.defined_condition, DefinedCondition::PolicyViolation);
        assert_eq!(
            metrics.counter_sum("waddle.call.control.rate_limited", &[("surface", "turn")]),
            Some(1)
        );
    }

    #[test]
    fn stun_only_services_queries_bypass_the_turn_rate_limiter() {
        let jid = test_jid();
        let handler = ExtDiscoHandler::with_turn_credential_rate_limit(
            fixture_sfu(),
            Arc::new(TurnCredentialRateLimit::new(
                0,
                std::time::Duration::from_secs(30),
            )),
        );
        let iq = Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "stun-only".into(),
            payload: Element::builder("services", NS_EXT_DISCO)
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "stun")
                .build(),
        };

        let events = handler.handle(&iq, &ctx(&jid));

        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!("expected SendStanza")
        };
        let Stanza::Iq(reply) = *stanza else {
            panic!("expected Iq")
        };
        let Iq::Result {
            payload: Some(elem),
            ..
        } = *reply
        else {
            panic!("expected success reply")
        };
        let entries: Vec<&Element> = elem.children().filter(|c| c.name() == "service").collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].attr("type"), Some("stun"));
    }

    #[test]
    fn wrong_child_element_returns_bad_request() {
        let iq = Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "e3".into(),
            payload: Element::builder("frobnicate", NS_EXT_DISCO).build(),
        };
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!()
        };
        let Stanza::Iq(reply) = *stanza else { panic!() };
        let Iq::Error { error: err, .. } = *reply else {
            panic!("expected error")
        };
        assert_eq!(err.defined_condition, DefinedCondition::BadRequest);
    }

    #[test]
    fn wrong_namespace_returns_bad_request() {
        let iq = Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "e4".into(),
            payload: Element::builder("services", "urn:xmpp:other:1").build(),
        };
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!()
        };
        let Stanza::Iq(reply) = *stanza else { panic!() };
        let Iq::Error { error: err, .. } = *reply else {
            panic!("expected error")
        };
        assert_eq!(err.defined_condition, DefinedCondition::BadRequest);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn services_query_with_type_turn_returns_only_turn_entry() {
        // Minting bumps the process-wide credential counter; hold the
        // metrics lock so the counter assertions elsewhere stay exact.
        let _metrics = crate::telemetry::test_support::acquire().await;
        let iq = Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "f1".into(),
            payload: Element::builder("services", NS_EXT_DISCO)
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "turn")
                .build(),
        };
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!()
        };
        let Stanza::Iq(reply) = *stanza else { panic!() };
        let Iq::Result {
            payload: Some(elem),
            ..
        } = *reply
        else {
            panic!("expected result")
        };
        assert_eq!(elem.attr("type"), Some("turn"));
        let entries: Vec<&Element> = elem.children().filter(|c| c.name() == "service").collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].attr("type"), Some("turn"));
        assert_eq!(entries[0].attr("transport"), Some("udp"));
    }

    #[test]
    fn services_query_with_type_stun_skips_turn_mint() {
        let iq = Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "f2".into(),
            payload: Element::builder("services", NS_EXT_DISCO)
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "stun")
                .build(),
        };
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!()
        };
        let Stanza::Iq(reply) = *stanza else { panic!() };
        let Iq::Result {
            payload: Some(elem),
            ..
        } = *reply
        else {
            panic!("expected result")
        };
        assert_eq!(elem.attr("type"), Some("stun"));
        let entries: Vec<&Element> = elem.children().filter(|c| c.name() == "service").collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].attr("type"), Some("stun"));
        assert!(entries[0].attr("username").is_none());
    }

    #[test]
    fn services_query_with_unsupported_type_returns_bad_request() {
        let iq = Iq::Get {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "f3".into(),
            payload: Element::builder("services", NS_EXT_DISCO)
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "ftp")
                .build(),
        };
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!()
        };
        let Stanza::Iq(reply) = *stanza else { panic!() };
        let Iq::Error { error: err, .. } = *reply else {
            panic!("expected error")
        };
        assert_eq!(err.defined_condition, DefinedCondition::BadRequest);
    }

    #[test]
    fn iq_set_rejected_as_bad_request() {
        let iq = Iq::Set {
            from: Some("alice@waddle.test/desktop".parse().unwrap()),
            to: Some("waddle.test".parse().unwrap()),
            id: "e2".into(),
            payload: Element::builder("services", NS_EXT_DISCO).build(),
        };
        let jid = test_jid();
        let handler = ExtDiscoHandler::new(fixture_sfu());
        let events = handler.handle(&iq, &ctx(&jid));
        let OutboundEvent::SendStanza(stanza) = events.into_iter().next().unwrap() else {
            panic!()
        };
        let Stanza::Iq(reply) = *stanza else { panic!() };
        let Iq::Error { error: err, .. } = *reply else {
            panic!("expected error")
        };
        assert_eq!(err.defined_condition, DefinedCondition::BadRequest);
    }
}

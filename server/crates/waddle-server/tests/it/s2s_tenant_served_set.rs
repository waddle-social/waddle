//! S2S for every active tenant of a process (ADR-0021, ADR-0020 D10): the
//! domains the router serves are those of the active tenants, each with its
//! own services. Inbound traffic for any tenant's domain is accepted and
//! answered as that tenant, a local resource of any tenant sends from its
//! own domain, a domain no tenant serves is never read as the default
//! tenant's, and a manifest's trusted homes are its tenant's own.
//!
//! Two in-process deployments on loopback with the connection-manager
//! fixture's test CA: `home-a.test` (the default tenant) and `tenant-b.test`
//! (a second tenant of the same process) behind one S2S snapshot, and a peer
//! `home-b.test` that keeps what it receives.

// Each suite uses a different part of the shared fixture.
#[allow(dead_code, unused_imports)]
#[path = "s2s_routing_support/mod.rs"]
mod support;

use std::sync::Arc;

use jid::DomainPart;
use minidom::Element;
use support::{
    domain, jid, listener, send, start_routed_serving, try_send, wait_for, CapturingSink,
    Deployment, Pki, Routed, Spec, ARRIVES, HOME_A, HOME_B, QUIET,
};
use waddle_server::destination::{
    offer_iq, Destination, IqOffer, RemoteDestination, ServedDomains, ServedService,
    REMOTE_ROUTE_OFFER_TIMEOUT,
};
use waddle_server::s2s::conn::{ConnectError, ServiceOptions};
use waddle_server::s2s::route::{RouterLimits, ServedTenants};
use waddle_xmpp::xep::xep0199::NS_PING;
use xmpp_parsers::iq::Iq;

const TENANT_B: &str = "tenant-b.test";
/// A domain the S2S snapshot lists as local but that no tenant serves.
const NOBODY: &str = "nobody.test";
const BOB: &str = "bob@home-b.test/phone";
const ALICE_B: &str = "alice@tenant-b.test/phone";

fn ping(from: &str, to: &str, id: &str) -> Iq {
    Iq::Get {
        from: Some(jid(from)),
        to: Some(jid(to)),
        id: id.to_owned(),
        payload: Element::builder("ping", NS_PING).build(),
    }
}

fn tenant(domain: &'static str) -> ServedDomains {
    support::served(domain)
}

/// `home-a.test` routed with the S2S local domains `locals` and the active
/// tenants `tenants`, and `home-b.test` keeping what it receives.
async fn deployment(
    pki: &Pki,
    locals: &[&'static str],
    tenants: ServedTenants,
) -> (Routed, Deployment, Arc<CapturingSink>) {
    let (listener_a, address_a) = listener().await;
    let (listener_b, address_b) = listener().await;
    let mut spec_a = Spec::new(HOME_A, HOME_B);
    spec_a.local = locals.to_vec();
    spec_a.endpoints = vec![(HOME_B, address_b)];
    let mut spec_b = Spec::new(HOME_B, HOME_A);
    spec_b.allow = spec_a.local.clone();
    spec_b.private = spec_a.local.clone();
    spec_b.endpoints = spec_a
        .local
        .iter()
        .map(|local| (*local, address_a))
        .collect();
    let a = start_routed_serving(
        pki,
        &spec_a,
        listener_a,
        support::correlation_database("s2s-tenant-served-set").await,
        RouterLimits::default(),
        None,
        tenants,
    )
    .await;
    let sink = Arc::new(CapturingSink::default());
    let b = support::transport::start_with(
        pki,
        &spec_b,
        listener_b,
        ServiceOptions {
            sink: sink.clone(),
            ..Default::default()
        },
    )
    .await;
    (a, b, sink)
}

#[tokio::test]
async fn inbound_s2s_for_each_active_tenants_domain_is_answered_as_that_tenant() {
    let pki = Pki::new();
    let tenants = ServedTenants::fixed([tenant(HOME_A), tenant(TENANT_B)]);
    let (_a, b, captured) = deployment(&pki, &[HOME_A, TENANT_B], tenants).await;
    for (domain, id) in [(HOME_A, "ping-a"), (TENANT_B, "ping-b")] {
        send(&b, HOME_B, domain, ping(BOB, domain, id)).await;
        let reply = wait_for(ARRIVES, || captured.with_id(id).into_iter().next())
            .await
            .unwrap_or_else(|| panic!("{domain} answers"));
        assert_eq!(reply.attr("type"), Some("result"), "{domain}");
        // The answer comes from the tenant the peer addressed.
        assert_eq!(reply.attr("from"), Some(domain));
    }
}

#[tokio::test]
async fn a_second_tenants_domain_was_refused_while_only_the_first_was_served() {
    let pki = Pki::new();
    // The served set before S2S served the active tenants: one tenant's.
    let (_a, b, captured) = deployment(
        &pki,
        &[HOME_A, TENANT_B],
        ServedTenants::single(tenant(HOME_A)),
    )
    .await;
    // The transport refuses the domain in the stream header.
    let _ = try_send(&b, HOME_B, TENANT_B, ping(BOB, TENANT_B, "ping-b")).await;
    assert!(
        wait_for(QUIET, || captured.with_id("ping-b").into_iter().next())
            .await
            .is_none(),
        "tenant B's domain is not served by a router that serves tenant A only"
    );
}

#[tokio::test]
async fn a_local_domain_no_tenant_serves_is_not_the_default_tenants() {
    let pki = Pki::new();
    let tenants = ServedTenants::fixed([tenant(HOME_A), tenant(TENANT_B)]);
    let (_a, b, captured) = deployment(&pki, &[HOME_A, TENANT_B, NOBODY], tenants).await;
    assert!(
        !try_send(&b, HOME_B, NOBODY, ping(BOB, NOBODY, "ping-nobody")).await,
        "the transport refuses a domain no tenant serves"
    );
    assert!(
        wait_for(QUIET, || captured.with_id("ping-nobody").into_iter().next())
            .await
            .is_none(),
        "an unresolvable tenant is refused, not answered by the default tenant"
    );
    // The tenants that are served still are.
    send(&b, HOME_B, TENANT_B, ping(BOB, TENANT_B, "ping-b")).await;
    assert!(
        wait_for(ARRIVES, || captured.with_id("ping-b").into_iter().next())
            .await
            .is_some()
    );
}

#[tokio::test]
async fn a_local_resource_of_each_tenant_sends_from_its_own_domain() {
    let pki = Pki::new();
    let tenants = ServedTenants::fixed([tenant(HOME_A), tenant(TENANT_B)]);
    let (a, _b, captured) = deployment(&pki, &[HOME_A, TENANT_B], tenants.clone()).await;
    let remote = |address: &str| match tenants.classify(Some(&jid(address))) {
        Destination::Remote(remote) => remote,
        other => panic!("{address} is not remote: {other:?}"),
    };
    let home = |domain: &str| -> DomainPart { domain.parse().expect("a domain") };
    for (sender, domain, id) in [
        ("alice@home-a.test/phone", HOME_A, "out-a"),
        (ALICE_B, TENANT_B, "out-b"),
    ] {
        let offer = offer_iq(
            &a.router,
            remote(HOME_B),
            ping(sender, HOME_B, id),
            &home(domain),
            REMOTE_ROUTE_OFFER_TIMEOUT,
        )
        .await;
        assert!(matches!(offer, IqOffer::Accepted), "{sender}: {offer:?}");
        let arrived = wait_for(ARRIVES, || captured.with_id(id).into_iter().next())
            .await
            .unwrap_or_else(|| panic!("{sender}'s ping reaches the peer"));
        // The origin is the sending tenant's domain, never the default's.
        assert_eq!(arrived.attr("from"), Some(sender));
    }

    // An account of a domain no tenant serves sends nothing.
    let stranger = offer_iq(
        &a.router,
        remote(HOME_B),
        ping("alice@nobody.test/phone", HOME_B, "out-nobody"),
        &home(NOBODY),
        REMOTE_ROUTE_OFFER_TIMEOUT,
    )
    .await;
    assert!(matches!(stranger, IqOffer::Refused { .. }), "{stranger:?}");
    assert!(captured.with_id("out-nobody").is_empty());
}

#[tokio::test]
async fn one_tenants_services_are_not_another_tenants() {
    let tenants = ServedTenants::fixed([tenant(HOME_A), tenant(TENANT_B)]);
    let part = |text: &str| -> DomainPart { text.parse().expect("a domain") };
    // Each tenant serves its own account and MUC domain.
    for domain in [HOME_A, TENANT_B, "muc.home-a.test", "muc.tenant-b.test"] {
        assert!(tenants.serves(&part(domain)), "{domain}");
    }
    assert!(tenants.is_account_domain(&part(TENANT_B)));
    // A MUC domain is no account domain, and a domain of nobody is served by
    // no tenant, however the tenants' names look.
    assert!(!tenants.is_account_domain(&part("muc.tenant-b.test")));
    assert!(!tenants.serves(&part(NOBODY)));
    assert!(!tenants.serves(&part("muc.nobody.test")));
    // Addresses classify against the tenant that serves their domain.
    assert!(matches!(
        tenants.classify(Some(&jid("room@muc.tenant-b.test"))),
        Destination::Service { .. }
    ));
    assert!(matches!(
        tenants.classify(Some(&jid("alice@tenant-b.test"))),
        Destination::LocalBare(_)
    ));
    assert!(matches!(
        tenants.classify(Some(&jid("alice@nobody.test"))),
        Destination::Remote(RemoteDestination { .. })
    ));
}

fn manifest(
    tenant_id: &str,
    trusted_homes: &[&str],
) -> waddle_server::server::tenancy_bootstrap::TenantManifestSpec {
    waddle_server::server::tenancy_bootstrap::TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        federation: waddle_server::server::tenancy_bootstrap::TenantFederationSpec {
            trusted_homes: trusted_homes
                .iter()
                .map(|home| (*home).to_owned())
                .collect(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn resolver(
    manifests: &[waddle_server::server::tenancy_bootstrap::TenantManifestSpec],
) -> Result<
    waddle_server::server::tenant_routing::TenantHostResolver,
    waddle_server::server::tenant_routing::TenantRoutingError,
> {
    use waddle_server::server::tenant_routing::{ResolvedTenant, TenantHostResolver};
    let fallback = ResolvedTenant::from_static_defaults(
        waddle_broker_core::identity::TenantId::parse(HOME_A).expect("tenant id"),
        "http://home-a.test",
        &url::Url::parse("ws://home-a.test/ws").expect("ws url"),
        HOME_A.parse().expect("domain"),
        "muc.home-a.test".parse().expect("muc domain"),
        "spaces.home-a.test".parse().expect("spaces jid"),
        waddle_server::server::tenant_admins::TenantAdmins::none(&HOME_A.parse().expect("domain")),
    )
    .expect("fallback tenant");
    TenantHostResolver::multi_tenant(fallback, manifests)
}

#[test]
fn trusted_homes_come_from_each_tenants_manifest() {
    use std::collections::BTreeSet;
    use waddle_server::server::tenant_routing::TenantTrustedHomes;
    let domain =
        |text: &str| waddle_xmpp::identity::CanonicalDomain::parse_exact(text).expect("domain");
    let resolver = resolver(&[
        manifest(HOME_A, &["trusted.example"]),
        manifest(TENANT_B, &[]),
    ])
    .expect("valid manifests");
    assert_eq!(
        resolver.trusted_homes_of_account_domain(HOME_A),
        TenantTrustedHomes::Listed(BTreeSet::from([domain("trusted.example")]))
    );
    // The second tenant does not read the first's list.
    assert_eq!(
        resolver.trusted_homes_of_account_domain(TENANT_B),
        TenantTrustedHomes::Listed(BTreeSet::new())
    );
    // A domain no active tenant serves trusts nothing.
    assert_eq!(
        resolver.trusted_homes_of_account_domain(NOBODY),
        TenantTrustedHomes::NoTenant
    );
}

#[test]
fn a_manifest_whose_trusted_home_is_unusable_disables_its_tenant_only() {
    for bad in [
        "Trusted.Example",
        "localhost",
        "tenant-b.test",
        "muc.tenant-b.test",
    ] {
        let rejected = resolver(&[manifest(HOME_A, &[]), manifest(TENANT_B, &[bad])]);
        assert!(rejected.is_err(), "{bad} must be refused");
    }
}

/// Reload `resolver`'s routing table to serve the tenants `manifests`
/// declare, as a tenants-directory reload does.
fn reload(
    resolver: &waddle_server::server::tenant_routing::TenantHostResolver,
    manifests: &[waddle_server::server::tenancy_bootstrap::TenantManifestSpec],
) {
    let table = resolver.build_table(manifests).expect("a usable table");
    resolver.replace_table(table);
}

async fn answered(
    peer: &Deployment,
    captured: &CapturingSink,
    to: &str,
    id: &str,
    wait: std::time::Duration,
) -> bool {
    if !try_send(peer, HOME_B, to, ping(BOB, to, id)).await {
        return false;
    }
    wait_for(wait, || captured.with_id(id).into_iter().next())
        .await
        .is_some()
}

#[tokio::test]
async fn a_tenant_removed_at_runtime_stops_being_served_and_serves_again_when_added() {
    let pki = Pki::new();
    let resolver = Arc::new(resolver(&[manifest(HOME_A, &[]), manifest(TENANT_B, &[])]).unwrap());
    let tenants = ServedTenants::of_resolver(Arc::clone(&resolver));
    let (a, b, captured) = deployment(&pki, &[HOME_A, TENANT_B], tenants.clone()).await;

    assert!(answered(&b, &captured, TENANT_B, "b-1", ARRIVES).await);

    // The tenant is removed with no restart: its domains are no longer
    // served, in the router and in the transport.
    reload(&resolver, &[manifest(HOME_A, &[])]);
    assert!(!tenants.serves(domain(TENANT_B).as_domain_ref()));
    assert!(!tenants.serves(&"muc.tenant-b.test".parse::<DomainPart>().expect("domain")));
    assert!(
        !answered(&b, &captured, TENANT_B, "b-2", QUIET).await,
        "a removed tenant's domain is not answered"
    );
    assert_eq!(
        a.deployment
            .handle
            .connect(&domain(TENANT_B), &domain(HOME_B))
            .await
            .err(),
        Some(ConnectError::NotLocal),
        "no stream is dialled from a removed tenant's domain"
    );
    // The tenant that stays is served throughout.
    assert!(answered(&b, &captured, HOME_A, "a-1", ARRIVES).await);

    // Added again, the domain is served again.
    reload(&resolver, &[manifest(HOME_A, &[]), manifest(TENANT_B, &[])]);
    assert!(answered(&b, &captured, TENANT_B, "b-3", ARRIVES).await);
}

#[tokio::test]
async fn a_tenant_added_at_runtime_is_served_when_the_snapshot_holds_its_credentials() {
    let pki = Pki::new();
    let resolver = Arc::new(resolver(&[manifest(HOME_A, &[])]).unwrap());
    let tenants = ServedTenants::of_resolver(Arc::clone(&resolver));
    let (a, b, captured) = deployment(&pki, &[HOME_A, TENANT_B], tenants.clone()).await;

    // The snapshot lists the domain, but no active tenant serves it.
    assert_eq!(
        a.deployment
            .handle
            .connect(&domain(TENANT_B), &domain(HOME_B))
            .await
            .err(),
        Some(ConnectError::NotLocal)
    );
    assert!(!answered(&b, &captured, TENANT_B, "b-0", QUIET).await);

    reload(&resolver, &[manifest(HOME_A, &[]), manifest(TENANT_B, &[])]);
    assert!(
        a.deployment
            .handle
            .connect(&domain(TENANT_B), &domain(HOME_B))
            .await
            .is_ok(),
        "an added tenant's domain is dialled from"
    );
}

#[tokio::test]
async fn tenants_of_a_resolver_do_not_see_each_others_domains() {
    let resolver = Arc::new(resolver(&[manifest(HOME_A, &[]), manifest(TENANT_B, &[])]).unwrap());
    let tenants = ServedTenants::of_resolver(Arc::clone(&resolver));
    let part = |text: &str| -> DomainPart { text.parse().expect("a domain") };
    // A tenant's services are listed beside its own domain only.
    let beside_a = tenants.services_beside(&part(HOME_A), ServedService::Muc);
    let beside_b = tenants.services_beside(&part(TENANT_B), ServedService::Muc);
    assert_eq!(beside_a, [part("muc.home-a.test")]);
    assert_eq!(beside_b, [part("muc.tenant-b.test")]);
    // Another tenant's service domain is no account domain of this one.
    assert!(!tenants.is_account_domain(&part("muc.tenant-b.test")));

    // After a removal the other tenant's list is unchanged and the removed
    // tenant's is empty.
    reload(&resolver, &[manifest(HOME_A, &[])]);
    assert_eq!(
        tenants.services_beside(&part(HOME_A), ServedService::Muc),
        beside_a
    );
    assert!(tenants
        .services_beside(&part(TENANT_B), ServedService::Muc)
        .is_empty());
    assert!(matches!(
        tenants.classify(Some(&jid("alice@tenant-b.test"))),
        Destination::Remote(_)
    ));
}

/// An account side that records who sent what to which account.
#[derive(Default)]
struct Received(std::sync::Mutex<Vec<(jid::Jid, jid::Jid, String)>>);

#[async_trait::async_trait]
impl waddle_server::s2s::route::LocalAccounts for Received {
    fn admits(
        &self,
        _principal: &waddle_server::s2s::route::RemotePrincipal,
        _to: &jid::BareJid,
    ) -> bool {
        true
    }

    async fn receive(
        &self,
        principal: &waddle_server::s2s::route::RemotePrincipal,
        to: &jid::Jid,
        stanza: waddle_xmpp::Stanza,
        _work: &waddle_server::s2s::route::AccountWork,
    ) -> Vec<waddle_xmpp::Stanza> {
        let id = match &stanza {
            waddle_xmpp::Stanza::Iq(iq) => iq.id().to_owned(),
            waddle_xmpp::Stanza::Message(m) => {
                m.id.as_ref().map(|i| i.0.clone()).unwrap_or_default()
            }
            waddle_xmpp::Stanza::Presence(p) => p.id.clone().unwrap_or_default(),
        };
        if let Ok(mut received) = self.0.lock() {
            received.push((jid::Jid::from(principal.address().clone()), to.clone(), id));
        }
        Vec::new()
    }

    async fn admits_request(
        &self,
        _principal: &waddle_server::s2s::route::RemotePrincipal,
        _to: &jid::FullJid,
        _room_occupant: bool,
    ) -> bool {
        true
    }

    async fn answer_bare_request(
        &self,
        _principal: &waddle_server::s2s::route::RemotePrincipal,
        _to: &jid::BareJid,
        _iq: Iq,
        _request: waddle_server::s2s::route::ProfileRequest,
    ) -> Option<Iq> {
        None
    }

    async fn may_send(&self, _account: &jid::BareJid) -> bool {
        true
    }
}

#[tokio::test]
async fn a_tenant_reaches_another_tenant_of_the_process_through_the_loopback() {
    let pki = Pki::new();
    let tenants = ServedTenants::fixed([tenant(HOME_A), tenant(TENANT_B)]);
    // The S2S transport is attached, as in every real deployment: a
    // co-hosted pair must still never be dialled.
    let (a, _b, captured) = deployment(&pki, &[HOME_A, TENANT_B], tenants.clone()).await;
    let accounts = Arc::new(Received::default());
    assert!(a.router.attach_accounts(accounts.clone()));

    let to_b = match tenant(HOME_A).classify(Some(&jid("bob@tenant-b.test"))) {
        Destination::Remote(remote) => remote,
        other => panic!("tenant B is remote to tenant A, not {other:?}"),
    };
    let home: DomainPart = HOME_A.parse().expect("a domain");
    let offer = offer_iq(
        &a.router,
        to_b,
        ping(
            "alice@home-a.test/phone",
            "bob@tenant-b.test/laptop",
            "loop-ab",
        ),
        &home,
        REMOTE_ROUTE_OFFER_TIMEOUT,
    )
    .await;
    assert!(matches!(offer, IqOffer::Accepted), "{offer:?}");
    // The request reaches the receiving tenant's account handling as the
    // sender's principal, and never the wire.
    let delivered = wait_for(ARRIVES, || {
        let delivered = a.delivery.iqs("loop-ab");
        (!delivered.is_empty()).then_some(delivered)
    })
    .await
    .expect("tenant B's inbound handling answers the request");
    // Tenant B's handling answered as tenant B (a request for a full JID
    // needs a presence subscription the sender lacks), and the answer came
    // back to the sending resource over the same loopback.
    let (to, answer) = &delivered[0];
    assert_eq!(to, &support::full("alice@home-a.test/phone"));
    match answer {
        Iq::Error { from, error, .. } => {
            assert_eq!(from, &Some(jid("bob@tenant-b.test")));
            assert_eq!(error.by, Some(jid("tenant-b.test")));
        }
        other => panic!("expected tenant B's refusal, got {other:?}"),
    }
    assert!(accounts.0.lock().map(|r| r.is_empty()).unwrap_or(false));
    assert!(
        captured.with_id("loop-ab").is_empty(),
        "a co-hosted stanza never leaves the process"
    );
}

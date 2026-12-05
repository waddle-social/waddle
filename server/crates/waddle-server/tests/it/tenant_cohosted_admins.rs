//! A tenant's `admins` may name an account of another tenant this server
//! hosts. Such an account is authenticated by its own tenant's accounts, so
//! it administers the tenant that lists it: an admin command addressed to
//! that tenant runs there, in its runtime, and service discovery of that
//! tenant says so. It administers no other tenant, loses the authority when
//! it is removed from the list or when its home tenant is no longer hosted,
//! and a non-administrator of any tenant is refused.
//!
//! Four tenants are hosted beside the default `example.com`:
//!
//! - `waddle.test` and `chat.test` list `david@academy.test` (an account of
//!   `academy.test`) as an administrator;
//! - `academy.test` lists only its own `david`;
//! - `other.test` lists only its own `bob`.
//!
//! The admin commands and the server-targeted `disco#info` a tenant answers
//! are XEP-0050 and XEP-0030 on the tenant's server JID.
#![cfg(feature = "test-support")]

use std::sync::Arc;

use jid::FullJid;
use minidom::Element;
use waddle_server::permissions::host_grant::{IssuancePolicy, PrincipalEvidence};
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_admins::{AdminClass, TenantAdmins};
use waddle_server::test_support::{
    dispatch_bound_iq, reload_tenants, websocket_state_with_tenants, WebSocketState,
};
use xmpp_parsers::iq::Iq;

const NS_COMMANDS: &str = "http://jabber.org/protocol/commands";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const NS_SERVER_INFO: &str = "urn:waddle:server-info:0";
const USERS_LIST: &str = "urn:waddle:admin:users:list:0";

fn tenant(tenant_id: &str, admins: &[&str]) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        admins: admins.iter().map(|admin| (*admin).to_owned()).collect(),
        hostnames: vec![format!("chat.{tenant_id}")],
        ..Default::default()
    }
}

fn tenants() -> Vec<TenantManifestSpec> {
    vec![
        tenant(
            "waddle.test",
            &["rawkode@waddle.test", "david@academy.test"],
        ),
        tenant("chat.test", &["rawkode@chat.test", "david@academy.test"]),
        tenant("academy.test", &["david@academy.test"]),
        tenant("other.test", &["bob@other.test"]),
    ]
}

fn session(jid: &str) -> FullJid {
    jid.parse().expect("full JID")
}

fn command(id: &str, to: &str, node: &str) -> Iq {
    Iq::Set {
        from: None,
        to: Some(to.parse().expect("to")),
        id: id.to_owned(),
        payload: Element::builder("command", NS_COMMANDS)
            .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
            .attr(minidom::rxml::xml_ncname!("action").to_owned(), "execute")
            .build(),
    }
}

fn disco_info(id: &str, to: &str) -> Iq {
    Iq::Get {
        from: None,
        to: Some(to.parse().expect("to")),
        id: id.to_owned(),
        payload: Element::builder("query", NS_DISCO_INFO).build(),
    }
}

async fn state(manifests: &[TenantManifestSpec]) -> Arc<WebSocketState> {
    let state = websocket_state_with_tenants(manifests).await;
    let registry = &state.deps.protocol.command_registry;
    waddle_server::admin::users_list::register(registry, Arc::clone(&state.deps.app_state)).await;
    waddle_server::admin::delete_user::register(registry, Arc::clone(&state.deps.app_state)).await;
    state
}

fn reply(replies: &[String]) -> Element {
    replies
        .first()
        .expect("a reply")
        .parse()
        .expect("reply XML")
}

fn is_result(reply: &Element) -> bool {
    reply.attr("type") == Some("result")
}

fn is_forbidden(reply: &Element) -> bool {
    reply.attr("type") == Some("error")
        && reply.children().any(|child| {
            child.name() == "error" && child.children().any(|c| c.name() == "forbidden")
        })
}

/// Whether the `disco#info` result carries `waddle#server_affiliation=owner`.
fn says_owner(reply: &Element) -> bool {
    is_result(reply)
        && reply
            .children()
            .flat_map(Element::children)
            .filter(|child| child.is("x", "jabber:x:data"))
            .flat_map(Element::children)
            .any(|field| {
                field.attr("var") == Some("waddle#server_affiliation")
                    && field.children().any(|value| value.text() == "owner")
            })
}

fn names_server_info(replies: &[String]) -> bool {
    replies.iter().any(|frame| frame.contains(NS_SERVER_INFO))
}

#[tokio::test]
async fn an_admin_of_a_tenant_runs_a_command_addressed_to_it() {
    let state = state(&tenants()).await;
    let david = session("david@academy.test/web");

    for target in ["waddle.test", "chat.test", "academy.test"] {
        let replies = dispatch_bound_iq(&state, &david, command("list", target, USERS_LIST)).await;
        assert!(
            is_result(&reply(&replies)),
            "david administers {target}: {replies:?}"
        );
    }
}

#[tokio::test]
async fn a_non_admin_is_forbidden_and_an_admin_of_one_tenant_is_not_admin_of_another() {
    let state = state(&tenants()).await;

    // bob administers other.test only.
    let bob = session("bob@other.test/web");
    for target in ["waddle.test", "chat.test", "academy.test"] {
        let replies = dispatch_bound_iq(&state, &bob, command("list", target, USERS_LIST)).await;
        assert!(
            is_forbidden(&reply(&replies)),
            "bob at {target}: {replies:?}"
        );
    }
    let replies = dispatch_bound_iq(&state, &bob, command("own", "other.test", USERS_LIST)).await;
    assert!(is_result(&reply(&replies)));

    // david administers waddle.test, chat.test and academy.test, not other.test.
    let david = session("david@academy.test/web");
    let replies =
        dispatch_bound_iq(&state, &david, command("other", "other.test", USERS_LIST)).await;
    assert!(
        is_forbidden(&reply(&replies)),
        "david is no admin of other.test: {replies:?}"
    );

    // Another account of academy.test is no administrator anywhere else.
    let eve = session("eve@academy.test/web");
    for target in ["waddle.test", "chat.test", "academy.test"] {
        let replies = dispatch_bound_iq(&state, &eve, command("list", target, USERS_LIST)).await;
        assert!(
            is_forbidden(&reply(&replies)),
            "eve at {target}: {replies:?}"
        );
    }
}

#[tokio::test]
async fn a_command_addressed_to_an_unhosted_domain_or_not_for_a_tenant_is_refused() {
    let state = state(&tenants()).await;
    let david = session("david@academy.test/web");

    for iq in [
        command("gone", "gone.test", USERS_LIST),
        // A service domain of a tenant is not a tenant's server JID.
        command("muc", "muc.waddle.test", USERS_LIST),
        // A command that acts on the requester's own tenant is answered at
        // the requester's own domain only.
        command("dm", "waddle.test", "urn:waddle:group-dm:create:0"),
    ] {
        let replies = dispatch_bound_iq(&state, &david, iq).await;
        let reply = reply(&replies);
        assert_eq!(reply.attr("type"), Some("error"));
        assert!(!is_result(&reply));
    }
}

#[tokio::test]
async fn a_removed_admin_loses_authority() {
    let state = state(&tenants()).await;
    let david = session("david@academy.test/web");
    let replies = dispatch_bound_iq(&state, &david, command("a", "waddle.test", USERS_LIST)).await;
    assert!(is_result(&reply(&replies)));

    // waddle.test drops david; chat.test still lists him.
    let mut next = tenants();
    next[0] = tenant("waddle.test", &["rawkode@waddle.test"]);
    reload_tenants(&state, &next);
    let replies = dispatch_bound_iq(&state, &david, command("b", "waddle.test", USERS_LIST)).await;
    assert!(is_forbidden(&reply(&replies)), "{replies:?}");
    let replies = dispatch_bound_iq(&state, &david, command("c", "chat.test", USERS_LIST)).await;
    assert!(is_result(&reply(&replies)));
}

#[tokio::test]
async fn an_entry_is_inert_while_its_home_tenant_is_not_hosted() {
    let state = state(&tenants()).await;
    let app_state = &state.deps.app_state;
    let david: jid::BareJid = "david@academy.test".parse().expect("bare JID");
    let scope_of = |domain: &str| {
        let tenant = app_state
            .tenant_resolver
            .active_tenants()
            .into_iter()
            .find(|tenant| tenant.xmpp_domain.as_str() == domain)
            .expect("active tenant");
        tenant.admins
    };

    // As read from the manifest the entry is a candidate; the server
    // resolves it against the hosted tenants whenever it decides.
    let waddle = scope_of("waddle.test");
    assert!(waddle
        .admins()
        .iter()
        .any(|admin| admin.jid() == &david && admin.class() == AdminClass::Unresolved));

    // academy.test goes away: its account is no administrator of anything,
    // and its own domain no longer answers a command.
    let without_academy: Vec<_> = tenants()
        .into_iter()
        .filter(|manifest| manifest.tenant_id != "academy.test")
        .collect();
    reload_tenants(&state, &without_academy);
    let bob = session("bob@other.test/web");
    let resolved = app_state.tenant_resolver.active_tenants();
    assert!(resolved
        .iter()
        .all(|tenant| tenant.xmpp_domain.as_str() != "academy.test"));
    let replies = dispatch_bound_iq(&state, &bob, command("x", "waddle.test", USERS_LIST)).await;
    assert!(is_forbidden(&reply(&replies)));

    // It comes back: the entry is honoured again without any edit.
    reload_tenants(&state, &tenants());
    let david_session = session("david@academy.test/web");
    let replies = dispatch_bound_iq(
        &state,
        &david_session,
        command("y", "waddle.test", USERS_LIST),
    )
    .await;
    assert!(is_result(&reply(&replies)), "{replies:?}");
}

#[tokio::test]
async fn disco_reports_owner_for_the_tenants_an_account_administers() {
    let state = state(&tenants()).await;
    let david = session("david@academy.test/web");

    for target in ["waddle.test", "chat.test", "academy.test"] {
        let replies = dispatch_bound_iq(&state, &david, disco_info("d", target)).await;
        assert!(
            says_owner(&reply(&replies)),
            "david at {target}: {replies:?}"
        );
    }
    // Not other.test: it is answered as any tenant is for a stranger.
    let replies = dispatch_bound_iq(&state, &david, disco_info("d", "other.test")).await;
    assert!(!says_owner(&reply(&replies)));

    // A stranger of waddle.test learns nothing of it.
    let eve = session("eve@academy.test/web");
    let replies = dispatch_bound_iq(&state, &eve, disco_info("d", "waddle.test")).await;
    assert!(!says_owner(&reply(&replies)));
    assert!(!names_server_info(&replies));
    // An account's own tenant stays as it was.
    let replies = dispatch_bound_iq(&state, &eve, disco_info("d", "academy.test")).await;
    assert!(!says_owner(&reply(&replies)));
}

#[tokio::test]
async fn the_commands_listed_for_an_administered_tenant_are_the_administering_ones() {
    let state = state(&tenants()).await;
    let david = session("david@academy.test/web");
    let items = Iq::Get {
        from: None,
        to: Some("waddle.test".parse().expect("to")),
        id: "items".to_owned(),
        payload: Element::builder("query", "http://jabber.org/protocol/disco#items")
            .attr(minidom::rxml::xml_ncname!("node").to_owned(), NS_COMMANDS)
            .build(),
    };
    let replies = dispatch_bound_iq(&state, &david, items.clone()).await;
    let reply_el = reply(&replies);
    assert!(is_result(&reply_el), "{replies:?}");
    let nodes: Vec<String> = reply_el
        .children()
        .flat_map(Element::children)
        .filter_map(|item| item.attr("node").map(str::to_owned))
        .collect();
    assert!(nodes.contains(&USERS_LIST.to_owned()));
    assert!(nodes
        .iter()
        .all(|node| node != "urn:waddle:group-dm:create:0"));

    // bob administers nothing at waddle.test.
    let bob = session("bob@other.test/web");
    let replies = dispatch_bound_iq(&state, &bob, items).await;
    assert_eq!(reply(&replies).attr("type"), Some("error"));
}

#[test]
fn a_co_hosted_admin_is_admitted_for_privilege_and_other_accounts_of_its_home_are_not() {
    use std::str::FromStr;
    let domain = jid::DomainPart::from_str("waddle.test").expect("domain");
    let admins = TenantAdmins::parse(&domain, &["rawkode@waddle.test", "david@academy.test"])
        .expect("admins")
        .resolved_against(|home| home == "academy.test" || home == "waddle.test");
    let served = waddle_server::permissions::host_grant::ServedAccountDomains::new([
        waddle_xmpp::identity::CanonicalDomain::parse_exact("waddle.test").expect("domain"),
    ]);
    let principals = waddle_server::permissions::host_grant::PrincipalPolicy::local(served)
        .with_co_hosted([
            waddle_xmpp::identity::CanonicalDomain::parse_exact("academy.test").expect("domain"),
            waddle_xmpp::identity::CanonicalDomain::parse_exact("other.test").expect("domain"),
        ])
        .with_admins(admins.jids().iter().cloned());
    let issuance = IssuancePolicy::for_principals(&principals, []).expect("policy");
    let bare = |text: &str| -> jid::BareJid { text.parse().expect("bare JID") };

    assert!(issuance.admits_privileged_subject(&bare("rawkode@waddle.test")));
    assert!(issuance.admits_privileged_subject(&bare("david@academy.test")));
    // Other co-hosted accounts, at the admin's home or elsewhere, stay refused.
    assert!(!issuance.admits_privileged_subject(&bare("eve@academy.test")));
    assert!(!issuance.admits_privileged_subject(&bare("bob@other.test")));
    // The privilege is the exact account's, case and all, and no service's.
    assert!(!issuance.admits_privileged_subject(&bare("academy.test")));

    // Without a stream the administrator is as an account of the tenant;
    // every other co-hosted account is a remote principal.
    let served = |account: &str| {
        matches!(
            principals.witness(&bare(account), &PrincipalEvidence::NoStream),
            waddle_server::permissions::host_grant::PrincipalWitness::Served
        )
    };
    assert!(served("david@academy.test"));
    assert!(!served("eve@academy.test"));
    assert!(!served("bob@other.test"));
}

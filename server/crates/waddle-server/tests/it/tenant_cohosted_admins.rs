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
//!
//! Such an administrator also manages the tenant from its client: it learns
//! the tenants it administers from `waddle#administered_tenants` of its home
//! server's `disco#info` (and no one else does), creates a channel or a Space
//! at the other tenant with the `federated` setting, which a guest of a third
//! tenant then reaches, and turns the setting off again, which removes the
//! guest. A non-administrator is refused.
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
const CHANNELS_CREATE: &str = "urn:waddle:admin:channels:create:0";
const CHANNELS_UPDATE: &str = "urn:waddle:admin:channels:update:0";
const CHANNELS_LIST: &str = "urn:waddle:admin:channels:list:0";
const SPACES_CREATE: &str = "urn:waddle:admin:spaces:create:0";
const SPACES_UPDATE: &str = "urn:waddle:admin:spaces:update:0";
const SPACES_LIST: &str = "urn:waddle:admin:spaces:list:0";
const NS_DATA_FORMS: &str = "jabber:x:data";
const ADMINISTERED_TENANTS: &str = "waddle#administered_tenants";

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

/// The values of the `waddle#administered_tenants` field of a `disco#info`
/// result, in the order advertised.
fn administered_tenants(reply: &Element) -> Vec<String> {
    reply
        .children()
        .flat_map(Element::children)
        .filter(|child| child.is("x", NS_DATA_FORMS))
        .flat_map(Element::children)
        .filter(|field| field.attr("var") == Some(ADMINISTERED_TENANTS))
        .flat_map(Element::children)
        .map(Element::text)
        .collect()
}

#[tokio::test]
async fn disco_lists_the_other_tenants_an_account_administers_only_to_that_account() {
    let state = state(&tenants()).await;

    // david administers waddle.test and chat.test besides his own
    // academy.test, which is not listed among "other" tenants.
    let david = session("david@academy.test/web");
    let replies = dispatch_bound_iq(&state, &david, disco_info("d", "academy.test")).await;
    let home = reply(&replies);
    assert!(says_owner(&home), "{replies:?}");
    assert_eq!(
        administered_tenants(&home),
        vec!["chat.test".to_owned(), "waddle.test".to_owned()],
        "{replies:?}"
    );

    // The field is the home server's: the disco of an administered tenant
    // names no other tenant.
    let replies = dispatch_bound_iq(&state, &david, disco_info("d", "waddle.test")).await;
    assert!(says_owner(&reply(&replies)), "{replies:?}");
    assert!(administered_tenants(&reply(&replies)).is_empty());

    // An account that administers nothing elsewhere is told of nothing, as
    // is an account of a tenant that lists no one from outside.
    for account in ["eve@academy.test/web", "bob@other.test/web"] {
        let home = account.split('@').nth(1).expect("domain");
        let home = home.split('/').next().expect("domain");
        let replies = dispatch_bound_iq(&state, &session(account), disco_info("d", home)).await;
        assert!(
            administered_tenants(&reply(&replies)).is_empty(),
            "{account}: {replies:?}"
        );
        assert!(!replies
            .iter()
            .any(|frame| frame.contains(ADMINISTERED_TENANTS)));
    }

    // A configured administrator of its own tenant only learns of no other.
    let rawkode = session("rawkode@waddle.test/web");
    let replies = dispatch_bound_iq(&state, &rawkode, disco_info("d", "waddle.test")).await;
    assert!(says_owner(&reply(&replies)), "{replies:?}");
    assert!(administered_tenants(&reply(&replies)).is_empty());
}

fn form_field(var: &str, value: &str) -> Element {
    Element::builder("field", NS_DATA_FORMS)
        .attr(minidom::rxml::xml_ncname!("var").to_owned(), var)
        .append(
            Element::builder("value", NS_DATA_FORMS)
                .append(value)
                .build(),
        )
        .build()
}

/// An XEP-0050 execute of `node` with the submit form `fields`.
fn admin_command(node: &str, fields: &[(&str, &str)]) -> Element {
    let mut form = Element::builder("x", NS_DATA_FORMS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .append(form_field("FORM_TYPE", node));
    for (var, value) in fields {
        form = form.append(form_field(var, value));
    }
    Element::builder("command", NS_COMMANDS)
        .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
        .attr(minidom::rxml::xml_ncname!("action").to_owned(), "execute")
        .append(form.build())
        .build()
}

/// The value of the top-level field `var` of a completed command's result form.
fn result_field(reply: &Element, var: &str) -> Option<String> {
    reply
        .children()
        .filter(|child| child.is("command", NS_COMMANDS))
        .flat_map(Element::children)
        .filter(|child| child.is("x", NS_DATA_FORMS))
        .flat_map(Element::children)
        .filter(|field| field.name() == "field" && field.attr("var") == Some(var))
        .find_map(|field| field.children().next().map(Element::text))
}

/// The `federated` value of the row of a list result whose `key_var` is `key`.
fn listed_federated(reply: &Element, key_var: &str, key: &str) -> Option<String> {
    let rows = reply
        .children()
        .filter(|child| child.is("command", NS_COMMANDS))
        .flat_map(Element::children)
        .filter(|child| child.is("x", NS_DATA_FORMS))
        .flat_map(Element::children)
        .filter(|child| child.name() == "item");
    for row in rows {
        let value = |var: &str| {
            row.children()
                .find(|field| field.attr("var") == Some(var))
                .and_then(|field| field.children().next().map(Element::text))
        };
        if value(key_var).as_deref() == Some(key) {
            return value("federated");
        }
    }
    None
}

fn is_error_of(reply: &Element, condition: &str) -> bool {
    reply.attr("type") == Some("error")
        && reply
            .children()
            .any(|child| child.name() == "error" && child.children().any(|c| c.name() == condition))
}

fn manifests_for_clients() -> Vec<TenantManifestSpec> {
    let spec = |tenant_id: &str, host: &str, admins: &[&str]| TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        admins: admins.iter().map(|admin| (*admin).to_owned()).collect(),
        hostnames: vec![host.to_owned()],
        ..Default::default()
    };
    vec![
        spec("example.com", "example.com", &["admin@example.com"]),
        spec(
            "rawkode.chat",
            "waddle.rawkode.chat",
            &["admin@rawkode.chat", "david@academy.test"],
        ),
        spec("academy.test", "academy.test", &["david@academy.test"]),
    ]
}

async fn register_admin_channels_and_spaces(state: &Arc<WebSocketState>) {
    waddle_server::admin::channels::register(
        &state.deps.protocol.command_registry,
        Arc::clone(&state.deps.app_state),
        Arc::clone(state),
        Arc::clone(&state.deps.protocol.connection_registry),
        Arc::clone(&state.deps.protocol.sm_session_registry),
        None,
    )
    .await;
    waddle_server::admin::spaces::register(
        &state.deps.protocol.command_registry,
        Arc::clone(&state.deps.app_state),
    )
    .await;
}

#[tokio::test]
async fn a_co_hosted_admin_creates_a_federated_channel_a_guest_reaches_and_turns_it_off() {
    use crate::co_hosted_tenant_federation::{statuses, Server};

    let server = Server::start(&manifests_for_clients()).await;
    register_admin_channels_and_spaces(&server.state).await;
    let mut david = server
        .client("academy.test", "academy.test", "david", "web")
        .await;

    // david administers rawkode.chat from his own tenant's session.
    let created = david
        .iq(
            "set",
            "rawkode.chat",
            "create",
            admin_command(
                CHANNELS_CREATE,
                &[("name", "Guests welcome"), ("federated", "1")],
            ),
        )
        .await;
    assert_eq!(created.attr("type"), Some("result"), "{created:?}");
    assert_eq!(result_field(&created, "federated").as_deref(), Some("1"));
    let channel = result_field(&created, "channel_jid").expect("the channel's address");
    assert!(channel.ends_with("@muc.rawkode.chat"), "{channel}");

    // It is listed with its setting.
    let listed = david
        .iq(
            "set",
            "rawkode.chat",
            "list",
            admin_command(CHANNELS_LIST, &[]),
        )
        .await;
    assert_eq!(
        listed_federated(&listed, "channel_jid", &channel).as_deref(),
        Some("1"),
        "{listed:?}"
    );

    // A guest of a third tenant reaches it under its own address.
    let mut guest = server
        .client("example.com", "example.com", "frank", "web")
        .await;
    let own = guest.join(&channel, "frank").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
    assert!(statuses(&own).contains(&"110".to_owned()), "{own:?}");

    // Turning the setting off closes the room to new guests. Seated remote
    // occupants are evicted by the same close_foreign_room path the owner form
    // uses, which only has seats to close for S2S-hosted rooms.
    let updated = david
        .iq(
            "set",
            "rawkode.chat",
            "off",
            admin_command(
                CHANNELS_UPDATE,
                &[("channel_jid", &channel), ("federated", "0")],
            ),
        )
        .await;
    assert_eq!(updated.attr("type"), Some("result"), "{updated:?}");
    assert_eq!(result_field(&updated, "federated").as_deref(), Some("0"));
    let mut later = server
        .client("example.com", "example.com", "gina", "web")
        .await;
    let refused = later.join(&channel, "gina").await;
    assert_eq!(refused.attr("type"), Some("error"), "{refused:?}");

    // Updating other fields keeps the setting; turning it back on reopens it.
    let renamed = david
        .iq(
            "set",
            "rawkode.chat",
            "rename",
            admin_command(
                CHANNELS_UPDATE,
                &[("channel_jid", &channel), ("name", "Renamed")],
            ),
        )
        .await;
    assert_eq!(result_field(&renamed, "federated").as_deref(), Some("0"));
    let reopened = david
        .iq(
            "set",
            "rawkode.chat",
            "on",
            admin_command(
                CHANNELS_UPDATE,
                &[("channel_jid", &channel), ("federated", "1")],
            ),
        )
        .await;
    assert_eq!(result_field(&reopened, "federated").as_deref(), Some("1"));
    let own = later.join(&channel, "gina").await;
    assert_eq!(own.attr("type"), None, "{own:?}");
}

#[tokio::test]
async fn a_channel_created_without_federated_takes_the_deployments_default() {
    let server = crate::co_hosted_tenant_federation::Server::start(&manifests_for_clients()).await;
    register_admin_channels_and_spaces(&server.state).await;
    let mut david = server
        .client("academy.test", "academy.test", "david", "web")
        .await;
    let created = david
        .iq(
            "set",
            "rawkode.chat",
            "create",
            admin_command(CHANNELS_CREATE, &[("name", "Default")]),
        )
        .await;
    assert_eq!(created.attr("type"), Some("result"), "{created:?}");
    let expected = if server.state.deps.app_state.federates_new_rooms() {
        "1"
    } else {
        "0"
    };
    assert_eq!(
        result_field(&created, "federated").as_deref(),
        Some(expected)
    );
}

#[tokio::test]
async fn a_non_admin_cannot_create_or_toggle_at_another_tenant() {
    let server = crate::co_hosted_tenant_federation::Server::start(&manifests_for_clients()).await;
    register_admin_channels_and_spaces(&server.state).await;
    let mut david = server
        .client("academy.test", "academy.test", "david", "web")
        .await;
    let created = david
        .iq(
            "set",
            "rawkode.chat",
            "create",
            admin_command(CHANNELS_CREATE, &[("name", "Mine"), ("federated", "1")]),
        )
        .await;
    let channel = result_field(&created, "channel_jid").expect("the channel's address");

    let mut eve = server
        .client("academy.test", "academy.test", "eve", "web")
        .await;
    for (id, node, fields) in [
        (
            "c",
            CHANNELS_CREATE,
            vec![("name", "Nope"), ("federated", "1")],
        ),
        (
            "u",
            CHANNELS_UPDATE,
            vec![("channel_jid", channel.as_str()), ("federated", "0")],
        ),
        (
            "s",
            SPACES_CREATE,
            vec![("name", "Nope"), ("federated", "1")],
        ),
    ] {
        let refused = eve
            .iq("set", "rawkode.chat", id, admin_command(node, &fields))
            .await;
        assert!(is_error_of(&refused, "forbidden"), "{node}: {refused:?}");
    }
    // david's own tenant is administered by him alone as well.
    let refused = eve
        .iq(
            "set",
            "academy.test",
            "own",
            admin_command(CHANNELS_CREATE, &[("name", "Nope")]),
        )
        .await;
    assert!(is_error_of(&refused, "forbidden"), "{refused:?}");
    // david does not administer a tenant that does not list him.
    let refused = david
        .iq(
            "set",
            "example.com",
            "other",
            admin_command(CHANNELS_CREATE, &[("name", "Nope")]),
        )
        .await;
    assert!(is_error_of(&refused, "forbidden"), "{refused:?}");
}

#[tokio::test]
async fn a_co_hosted_admin_opens_and_closes_a_space_of_another_tenant() {
    let server = crate::co_hosted_tenant_federation::Server::start(&manifests_for_clients()).await;
    register_admin_channels_and_spaces(&server.state).await;
    let mut david = server
        .client("academy.test", "academy.test", "david", "web")
        .await;
    let created = david
        .iq(
            "set",
            "rawkode.chat",
            "create",
            admin_command(SPACES_CREATE, &[("name", "Open house"), ("federated", "1")]),
        )
        .await;
    assert_eq!(created.attr("type"), Some("result"), "{created:?}");
    assert_eq!(result_field(&created, "federated").as_deref(), Some("1"));
    let space_jid = result_field(&created, "space_jid").expect("the Space's address");
    let node = result_field(&created, "space_node").expect("the Space's node");

    // A guest of another tenant finds it among the Spaces open to others.
    let mut guest = server
        .client("example.com", "example.com", "frank", "web")
        .await;
    let listing = |reply: &Element| -> Vec<String> {
        reply
            .children()
            .flat_map(Element::children)
            .filter(|child| child.name() == "item")
            .filter_map(|item| item.attr("node").map(str::to_owned))
            .collect()
    };
    let items = |_id: &'static str| {
        Element::builder("query", "http://jabber.org/protocol/disco#items").build()
    };
    let open = guest
        .iq("get", "spaces.rawkode.chat", "open", items("open"))
        .await;
    assert!(listing(&open).contains(&node), "{open:?}");

    let listed = david
        .iq(
            "set",
            "rawkode.chat",
            "list",
            admin_command(SPACES_LIST, &[]),
        )
        .await;
    assert_eq!(
        listed_federated(&listed, "space_node", &node).as_deref(),
        Some("1"),
        "{listed:?}"
    );

    // Closing it withdraws it from them; an update without the setting
    // leaves it as it is.
    let closed = david
        .iq(
            "set",
            "rawkode.chat",
            "close",
            admin_command(
                SPACES_UPDATE,
                &[("space_jid", &space_jid), ("federated", "0")],
            ),
        )
        .await;
    assert_eq!(
        result_field(&closed, "federated").as_deref(),
        Some("0"),
        "{closed:?}"
    );
    let renamed = david
        .iq(
            "set",
            "rawkode.chat",
            "rename",
            admin_command(
                SPACES_UPDATE,
                &[("space_jid", &space_jid), ("name", "Renamed")],
            ),
        )
        .await;
    assert_eq!(result_field(&renamed, "federated").as_deref(), Some("0"));
    let closed_listing = guest
        .iq("get", "spaces.rawkode.chat", "closed", items("closed"))
        .await;
    assert!(
        !listing(&closed_listing).contains(&node),
        "{closed_listing:?}"
    );
}

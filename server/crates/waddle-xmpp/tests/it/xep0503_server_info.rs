//! XEP-0503 Spaces / XEP-0128 — the authenticated server metadata form of
//! the server's `disco#info`: `waddle#server_affiliation` and
//! `waddle#administered_tenants`, the other co-hosted tenants an account
//! administers.

use minidom::Element;
use waddle_xmpp::xep::{
    build_server_info_form, SpaceAffiliation, FIELD_ADMINISTERED_TENANTS, NS_DATA_FORMS,
};

fn values(form: &Element, var: &str) -> Option<Vec<String>> {
    form.children()
        .find(|field| field.name() == "field" && field.attr("var") == Some(var))
        .map(|field| field.children().map(Element::text).collect())
}

#[test]
fn nothing_to_say_yields_no_form() {
    assert!(build_server_info_form(None, &[]).is_none());
}

#[test]
fn the_form_is_a_result_form_of_the_server_info_type() {
    let form = build_server_info_form(Some(SpaceAffiliation::Owner), &[]).expect("a form");
    assert!(form.is("x", NS_DATA_FORMS));
    assert_eq!(form.attr("type"), Some("result"));
    assert_eq!(
        values(&form, "FORM_TYPE"),
        Some(vec!["urn:waddle:server-info:0".to_owned()])
    );
    assert_eq!(
        values(&form, "waddle#server_affiliation"),
        Some(vec!["owner".to_owned()])
    );
    // No tenants administered: the field is left out, not advertised empty.
    assert_eq!(values(&form, FIELD_ADMINISTERED_TENANTS), None);
}

#[test]
fn administered_tenants_are_a_list_multi_field_in_the_order_given() {
    let tenants = vec!["chat.test".to_owned(), "waddle.test".to_owned()];
    let form = build_server_info_form(None, &tenants).expect("a form");
    let field = form
        .children()
        .find(|field| field.attr("var") == Some(FIELD_ADMINISTERED_TENANTS))
        .expect("the field");
    assert_eq!(field.attr("type"), Some("list-multi"));
    assert_eq!(values(&form, FIELD_ADMINISTERED_TENANTS), Some(tenants));
    // An account that owns no tenant of its own server still gets the field.
    assert_eq!(values(&form, "waddle#server_affiliation"), None);
}

#[test]
fn both_fields_share_one_form() {
    let form = build_server_info_form(Some(SpaceAffiliation::Owner), &["chat.test".to_owned()])
        .expect("a form");
    assert!(values(&form, "waddle#server_affiliation").is_some());
    assert!(values(&form, FIELD_ADMINISTERED_TENANTS).is_some());
}

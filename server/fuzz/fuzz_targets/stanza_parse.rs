//! Untrusted wire XML -> minidom element -> typed XMPP stanzas. Must never panic.
#![no_main]
use libfuzzer_sys::fuzz_target;
use minidom::Element;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let Ok(element) = text.parse::<Element>() else { return };
    let thread_parent = waddle_xmpp_core::parser_utils::extract_thread_parent(&element);
    let _ = xmpp_parsers::presence::Presence::try_from(element.clone());
    let _ = xmpp_parsers::iq::Iq::try_from(element.clone());
    if let Ok(mut message) = xmpp_parsers::message::Message::try_from(element.clone()) {
        if let Some(parent) = thread_parent {
            waddle_xmpp_core::parser_utils::reattach_thread_parent(&mut message, parent, element.ns().as_str());
        }
        let round_trip: Element = message.into();
        let _ = String::from(&round_trip);
    }
});

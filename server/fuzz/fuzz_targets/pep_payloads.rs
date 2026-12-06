//! PEP/PubSub item payload parsers and thread/attachment helpers on arbitrary elements.
#![no_main]
use libfuzzer_sys::fuzz_target;
use minidom::Element;
use waddle_xmpp_core::{xcal, xep0201, xep0470, xep0472, xep0501};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let Ok(element) = text.parse::<Element>() else { return };
    let _ = xep0472::parse_feed_entry("item", &element);
    let _ = xep0501::parse_story("item", &element);
    let _ = xep0470::parse_attachments_element(&element);
    let _ = xep0201::parse_thread_info(&element);
    let _ = xcal::parse_vcalendar_item("item", &element);
    let _ = xcal::parse_vcalendar_event("item", &element);
});

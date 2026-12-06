//! SASL2 (XEP-0388) element parsing, before authentication, on arbitrary elements.
#![no_main]
use libfuzzer_sys::fuzz_target;
use minidom::Element;
use waddle_xmpp_core::xep0388::{
    Sasl2Authenticate, Sasl2Challenge, Sasl2Data, Sasl2Failure, Sasl2Feature, Sasl2Response, Sasl2Success,
};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else { return };
    let _ = Sasl2Data::from_element_text(text);
    let Ok(element) = text.parse::<Element>() else { return };
    let _ = Sasl2Feature::from_element(&element);
    let _ = Sasl2Authenticate::from_element(&element);
    let _ = Sasl2Challenge::from_element(&element);
    let _ = Sasl2Response::from_element(&element);
    let _ = Sasl2Success::from_element(&element);
    let _ = Sasl2Failure::from_element(&element);
});

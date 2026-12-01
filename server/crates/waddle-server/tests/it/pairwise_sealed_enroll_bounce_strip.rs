#[path = "broker_test_support/cred_iq.rs"]
mod cred_iq;

use cred_iq::CredIqTestHarness;
use jid::{DomainPart, FullJid, Jid};
use waddle_server::credential_iq::{
    bounce_iq_error_xml_with_payload, bounce_outgoing_block_frames, bounce_undeliverable_iq_reply,
    bounce_unroutable_iq_reply, stanza_to_xml,
};
use waddle_server::destination::UnroutableReason;
use waddle_xmpp::stream_management::StreamManagementState;
use waddle_xmpp::telemetry::attributes::SmEvictionPath;
use waddle_xmpp::waddle_credential::NS_WADDLE_CREDENTIAL;
use waddle_xmpp::Stanza;
use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};

const PAIRWISE_SENTINEL: &str = "sk-waddle-pairwise-sealed-sentinel-f0e1d2c3";

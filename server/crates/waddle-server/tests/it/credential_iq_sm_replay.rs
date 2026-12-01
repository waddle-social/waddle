#[path = "broker_test_support/cred_iq.rs"]
mod cred_iq;

use cred_iq::CredIqTestHarness;
use waddle_broker::DestructionLedgerStore;
use waddle_server::credential_iq::stanza_to_xml;
use waddle_xmpp::stream_management::StreamManagementState;
use waddle_xmpp::telemetry::attributes::SmEvictionPath;
use waddle_xmpp::waddle_credential::CredentialResponse;
use waddle_xmpp::Stanza;
use xmpp_parsers::iq::Iq;

const SENTINEL: &str = "sk-waddle-sm-replay-sentinel-77889900";

#[path = "broker_test_support/cred_iq.rs"]
mod cred_iq;

use cred_iq::CredIqTestHarness;
use waddle_server::credential_iq::stanza_to_xml;
use waddle_xmpp::waddle_credential::{CredentialResponse, SealedPayloadXml};
use waddle_xmpp::Stanza;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

//! The SQLite receipt journal uses the caller's real shared backend.

use std::sync::Arc;

use uuid::Uuid;
use waddle_server::db::{Database, MigrationRunner};
use waddle_server::ingress_substrate::EffectReceiptKind;
use waddle_xmpp::ingress::MessageKey;

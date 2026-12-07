//! Re-publish the stores a test swapped on the protocol services.
//!
//! A test state's default tenant reads the same objects as the protocol
//! services (one set, as at startup). A test that replaces one of them after
//! construction (a failing blocklist, a database-backed pending queue) calls
//! [`WebSocketState::rebind_test_stores`] so the tenant runtimes serve the
//! replacement too.

use std::sync::Arc;

use super::WebSocketState;
use crate::server::tenant_runtime::SharedIngressStores;

impl WebSocketState {
    /// Make the tenant runtimes serve the ingress-side stores the protocol
    /// services hold now.
    pub fn rebind_test_stores(&self) {
        let protocol = &self.deps.protocol;
        self.deps
            .app_state
            .tenant_runtimes
            .rebind_shared_ingress(SharedIngressStores {
                mam_storage: Arc::clone(&protocol.mam_storage),
                inbox_storage: Arc::clone(&protocol.inbox_storage),
                pending_delivery_storage: Arc::clone(&protocol.pending_delivery_storage),
                blocking_storage: Arc::clone(&protocol.blocking_storage),
                threads_storage: Arc::clone(&protocol.threads_storage),
                push_store: Arc::clone(&protocol.push_store),
            });
    }
}

pub mod account_session_endings;
mod acme;
mod admin_listener;
pub(crate) mod audit_retention;
pub(crate) mod call_settings_audit;
mod call_tenant_gauge;
pub(crate) mod caps_resolution;
mod config;
pub mod declared_rooms;
mod deployment_operators;
pub(crate) mod dual_registration;
pub(crate) mod durable_membership;
pub(crate) mod extension_bot;
pub(crate) mod extension_bot_avatar;
pub(crate) mod extension_bot_rooms;
mod extension_commands;
pub mod extension_host_adapter;
mod extension_host_tools;
pub mod extension_inference_host;
mod fixed_account;
mod health;
mod http;
mod liveness;
pub(crate) mod process_metrics;
pub(crate) mod profile_publish_route;
pub(crate) mod room_permissions;
mod room_registry_gauge;
pub(crate) mod session_janitors;
mod state;
pub(crate) mod state_inventory;
pub(crate) mod state_inventory_metrics;
pub(crate) mod state_inventory_route;
pub mod tenancy_bootstrap;
pub mod tenant_admins;
pub(crate) mod tenant_background;
pub mod tenant_call_settings;
pub mod tenant_calls;
mod tenant_companions;
pub mod tenant_extensions;
pub mod tenant_inference_policy;
pub(crate) mod tenant_outboxes;
pub mod tenant_purge;
pub mod tenant_quotas;
pub mod tenant_routing;
pub mod tenant_row_move;
pub mod tenant_runtime;
pub(crate) mod tenant_scope;
pub mod tenant_services;
pub mod tenant_sfu;
pub(crate) mod tenant_sm;
pub mod tenant_storage;
pub(crate) mod tenant_sweeps;
#[cfg(feature = "test-support")]
pub(crate) mod test_sql_route;
pub(crate) mod topology;
mod trace;
pub(crate) mod visitor_host_sweep;
#[cfg(test)]
mod xmpp_account_state;
#[cfg(test)]
mod xmpp_app_state;
#[cfg(test)]
mod xmpp_auth_state;
mod xmpp_channels;
#[cfg(test)]
mod xmpp_permission_state;
#[cfg(test)]
mod xmpp_profile_state;
#[cfg(test)]
mod xmpp_roster_state;
#[cfg(test)]
mod xmpp_space_state;
#[cfg(test)]
mod xmpp_upload_state;
#[cfg(test)]
mod xmpp_user_storage_state;

pub(crate) mod bootstrap_membership;
pub(crate) mod managed_channel_policy;
pub(crate) mod routes;

#[cfg(feature = "test-support")]
pub use admin_listener::companion_report_for_test;
pub use extension_commands::decoupled_test_hooks::{
    build_websocket_state_for_test, run_extension_command_decoupled_for_test,
    DecoupledCommandDispatchHandle,
};
pub use extension_commands::validate_room_ai_output_mode;
pub use routes::interpret::effects;
/// Interpreter-only ingress planning seam, consumed by the authority cutover.
pub use routes::interpret::{build_plan_deps, plan_message_dispatch};
pub use routes::websocket::{spawn_decoupled_streaming_inference, StreamingInferenceSession};
#[cfg(feature = "test-support")]
pub use tenant_companions::spawn_companion_probes_for_test;
pub mod xmpp_state;

pub use config::{ResolvedXmppDatabaseUrl, XmppAcmeConfig};
pub use state::{AppState, AppStateDeps};

use crate::config::ServerConfig;
use crate::permissions::PermissionActor;
use acme::start_acme_runtime;
use anyhow::Result;
use fixed_account::{ensure_fixed_test_account, fixed_test_account_enabled};
use http::{start_http_server, HttpServerDeps};
use kameo::actor::Spawn;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::info;

#[cfg(test)]
mod tests;

mod lifecycle;
#[cfg(feature = "test-support")]
pub(crate) use config::resolve_xmpp_database_url_values;
pub use config::XmppConfig;
#[cfg(feature = "test-support")]
pub use fixed_account::{seed_fixed_test_account, FixedTestAccountConfig};
#[cfg(feature = "test-support")]
pub(crate) use http::{
    attach_pending_startup_for_test, attach_sm_startup_for_test, compose_application_routes,
    create_ingress_authority_for_test,
};
#[cfg(feature = "test-support")]
pub(crate) use http::{create_ingress_inbox_storage, InboxStartup};
pub(crate) use lifecycle::bootstrap_store_lineage;
#[cfg(feature = "test-support")]
pub use lifecycle::create_pubsub_storage;
#[cfg(feature = "test-support")]
pub(crate) use lifecycle::register_inbox_lineage;
pub use lifecycle::start;
pub use lifecycle::start_with_config;
#[cfg(feature = "test-support")]
pub(crate) use lifecycle::with_replica_privileged_issuance;

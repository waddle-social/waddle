#![recursion_limit = "256"]

/// Durable account-resource rows: one fenced row per full JID and the
/// committed outcome of each operation identity.
pub mod account_bindings;
/// The account coordinator: one authority per bare JID over the pure slot
/// state and the durable binding rows. Routing reads it only through its
/// typed selector.
pub mod account_coordinator;
pub mod actor_telemetry;
pub mod admin;
pub mod audit_trail;
pub mod auth;
pub mod call_binding;
pub mod call_binding_authority;
pub mod call_binding_runtime;
pub mod call_notices;
mod call_revoked_tokens;
pub mod call_teardown_outbox;
pub mod call_waiting_room;
pub mod channel_space_links;
pub mod config;
pub mod credential_iq;
pub mod db;
/// Typed destination classification and the remote-route hook for
/// client-originated stanzas (RFC 6120 §10).
pub use waddle_s2s::destination;
pub mod dnd_projection;
pub mod dnd_reader;
pub mod inbox;
/// Transactional ingress authority and bounded post-commit execution.
pub mod ingress;
/// Durable ingress authority for message identity, effects, and SM frontiers.
/// Dark Postgres-only ingress identity substrate (#1653), consumed by tests
/// now and by #1654 repositories later.
pub mod ingress_substrate;
/// Atomic PostgreSQL ingress transaction seam (#1654).
pub mod ingress_uow;
pub(crate) mod meeting_rooms;
pub mod metrics;
pub mod migrate_control_db;
pub mod muc_destroy_completion_outbox;
/// File-armed seam on the owner-IQ room destroy reply, for the cluster
/// suite. Absent from every build without the `test-support` feature.
#[cfg(feature = "test-support")]
pub(crate) mod muc_destroy_completion_seam;
pub mod node_lifecycle;
pub mod notification_activity;
pub mod notification_outbox;
pub mod notification_settings_projection;
pub mod occupancy_authority;
pub mod operator_cli;
pub mod pending_delivery;
pub mod pep_feed_bridge;
pub use waddle_permissions as permissions;
pub mod profile;
pub mod pubsub;
pub mod pubsub_authz;
pub(crate) mod pubsub_item_expiry;
mod push_display_names;
pub mod push_registrations;
pub mod push_service;
/// Durable, FIFO room-mutation broadcast effect queue (#1646).
pub mod room_effect_outbox;
pub(crate) mod room_observation;
pub mod room_policy;
/// Server-to-server transport for the federation profile (ADR-0020). Only
/// the certificate verifier exists; nothing in the running server uses it.
pub use waddle_s2s::s2s;
pub mod server;
/// The one enclosing graceful-shutdown deadline every stage derives from.
pub mod shutdown_deadline;
/// Durable XEP-0198 session authority: lifecycle, owner fence, counters and
/// retained frames. Serving paths reach it only through its typed selector.
pub mod sm_authority;
pub mod sm_persistence;
pub mod sm_promotion;
pub mod space_identity;
pub mod spaces_metadata;
pub mod spaces_pubsub_seed;
pub mod storage;
pub mod telemetry;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod threads;
pub use waddle_db::db_params;
pub use waddle_db::time;
pub mod vcard;
/// Which home a visitor's owner or admin standing was granted to.
pub mod visitor_standings;

pub use config::{ServerConfig, ServerMode};

/// Supervised WebSocket transport primitives for the future connection owner.
#[doc(hidden)]
pub mod websocket_transport;

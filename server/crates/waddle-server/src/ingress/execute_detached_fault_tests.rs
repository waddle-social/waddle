//! Durable progress survives executor cancellation and rolls back on storage faults.
use super::{
    execute_effects, terminalize_if_complete, Deps, Duration, Effect, EffectReceiptRepository,
    ExternalDeliveryEffect, ExternalEffect, ExternalOutcome, ImmediateSink, PlannedEffect, Stanza,
};
use crate::ingress::commit::commit_submission;
use crate::ingress::execute_uow::{FAIL_DELIVERY_PROGRESS_TX, STALL_DELIVERY_RESOURCE};
use crate::ingress::test_support::IngressFixture;
use crate::ingress_uow::DeliveryProgressRepository;
use crate::server::routes::interpret::DeliveryExecutionContext;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use waddle_xmpp::ingress::{EffectMessageIdentity, IngressEffectIntent};
use waddle_xmpp::stream_management::{
    DetachedSession, InMemorySmSessionRegistry, SmSessionRegistry,
};

async fn store_detached(sm: &InMemorySmSessionRegistry, resource: &jid::FullJid) {
    sm.store_session(DetachedSession {
        promotion_custody: waddle_xmpp::stream_management::PromotionCaptureCustody::never_claimed(),
        stream_id: resource.to_string(),
        user_id: resource.to_bare().to_string(),
        jid: resource.clone(),
        occupancy_session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
        inbound_count: 0,
        outbound_count: 0,
        last_acked: 0,
        replay_gap_through: None,
        unacked_stanzas: Vec::new(),
        max_resume_time: Some(300),
        detached_at: std::time::Instant::now(),
        carbons_enabled: false,
        roster_interested: false,
        blocklist_interested: false,
        presence_available: false,
        presence_show: None,
        presence_status: None,
        presence_priority: 0,
        presence_payloads: Vec::new(),
        pending_subscribes_flushed: false,
    })
    .await
    .expect("store detached session");
}

async fn append_count(sm: &InMemorySmSessionRegistry, resource: &jid::FullJid) -> usize {
    sm.peek_session(&resource.to_string())
        .await
        .expect("peek session")
        .expect("retained session")
        .unacked_stanzas
        .len()
}

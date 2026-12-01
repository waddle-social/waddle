//! XEP-0045 §7.4 rebuilt occupant copies retain the room-authored wire identity.
#[path = "ingress_cases/detached_progress_support.rs"]
pub mod detached_progress_support;
#[path = "ingress_support.rs"]
mod ingress_support;
#[path = "ingress_cases/muc_progress_support.rs"]
pub mod muc_progress_support;
use ingress_support::IngressFixture;

macro_rules! replay_case {
    ($sqlite:ident, $system:expr, $reconnect:expr, $old:expr) => {
        #[tokio::test]
        async fn $sqlite() {
            muc_progress_support::replay(IngressFixture::sqlite().await, $system, $reconnect, $old)
                .await;
        }
    };
}
replay_case!(
    xep0045_ingress_occupant_progress_replay_sqlite,
    false,
    false,
    false
);
replay_case!(
    xep0045_ingress_occupant_progress_system_sqlite,
    true,
    false,
    false
);
replay_case!(
    xep0045_ingress_occupant_progress_rejoined_sender_sqlite,
    false,
    true,
    false
);
replay_case!(
    xep0045_ingress_occupant_progress_old_sender_sqlite,
    false,
    false,
    true
);

#[tokio::test]
async fn xep0045_ingress_occupant_progress_departed_occupant_sqlite() {
    muc_progress_support::departed_occupant_maintenance(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn xep0045_ingress_occupant_progress_maintenance_sqlite() {
    muc_progress_support::maintenance(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn xep0045_archived_reflection_replay_sqlite() {
    muc_progress_support::archived_reflection_replay(IngressFixture::sqlite().await).await;
}

//! Origin-scoped test gates before and after durable admission.
//!
//! The gate before admission waits on the task, outside the transaction. The
//! commit transaction is one synchronous closure on the writer thread, so the
//! gate after admission blocks that thread until it is released, which holds
//! the transaction open exactly as the awaited gate used to.
use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use waddle_xmpp_core::xep0359::OriginId;

static GATES: LazyLock<Mutex<HashMap<OriginId, Arc<Gate>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    BeforeAdmission,
    AfterAdmission,
}

struct Gate {
    phase: Phase,
    entered: Semaphore,
    /// Released for a waiter on the task.
    release: Semaphore,
    /// Released for a waiter on the writer thread.
    released: Mutex<bool>,
    released_changed: Condvar,
}

pub(crate) struct Registration {
    origin: OriginId,
    gate: Arc<Gate>,
}

impl Registration {
    pub(crate) fn new(origin: OriginId) -> Self {
        Self::at_phase(origin, Phase::AfterAdmission)
    }

    pub(crate) fn before_admission(origin: OriginId) -> Self {
        Self::at_phase(origin, Phase::BeforeAdmission)
    }

    fn at_phase(origin: OriginId, phase: Phase) -> Self {
        let gate = Arc::new(Gate {
            phase,
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            released: Mutex::new(false),
            released_changed: Condvar::new(),
        });
        assert!(GATES
            .lock()
            .expect("gate registry")
            .insert(origin.clone(), Arc::clone(&gate))
            .is_none());
        Self { origin, gate }
    }

    pub(crate) async fn entered(&self) {
        self.gate
            .entered
            .acquire()
            .await
            .expect("entry gate")
            .forget();
    }

    pub(crate) fn release(&self) {
        self.gate.release.add_permits(1);
        *self.gate.released.lock().expect("release flag") = true;
        self.gate.released_changed.notify_all();
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        GATES.lock().expect("gate registry").remove(&self.origin);
        self.release();
    }
}

/// Blocks the calling (writer) thread until the gate is released, with a
/// bound so a test that never releases cannot wedge the writer for good.
pub(super) fn after_admission(origin: Option<&OriginId>) {
    let Some(gate) = take_gate(origin, Phase::AfterAdmission) else {
        return;
    };
    gate.entered.add_permits(1);
    let released = gate.released.lock().expect("release flag");
    let _ = gate
        .released_changed
        .wait_timeout_while(released, Duration::from_secs(30), |released| !*released)
        .expect("release flag");
}

pub(super) async fn before_admission(origin: Option<&OriginId>) {
    wait_at_phase(origin, Phase::BeforeAdmission).await;
}

fn take_gate(origin: Option<&OriginId>, phase: Phase) -> Option<Arc<Gate>> {
    origin.and_then(|origin| {
        let mut gates = GATES.lock().expect("gate registry");
        if gates.get(origin).is_some_and(|gate| gate.phase == phase) {
            gates.remove(origin)
        } else {
            None
        }
    })
}

async fn wait_at_phase(origin: Option<&OriginId>, phase: Phase) {
    if let Some(gate) = take_gate(origin, phase) {
        gate.entered.add_permits(1);
        gate.release.acquire().await.expect("release gate").forget();
    }
}

//! Commit fault-injection seams. Production defaults are no-ops; tests opt in
//! with task-local scopes, so concurrent connections remain independent.
//!
//! The commit transaction runs as one closure on the tenant's writer thread,
//! where task-locals are invisible. [`Faults::capture`] therefore reads the
//! scopes on the task that runs the attempt and hands the values to the
//! closure; [`Faults::restore`] gives back what the attempt did not consume.
use super::IngressDecisionClass;
#[cfg(test)]
use crate::ingress_uow::IngressUowError;

pub(super) fn observe_class(_class: IngressDecisionClass) {
    #[cfg(test)]
    let _ = OBSERVED_CLASS.try_with(|observed| observed.set(Some(_class)));
}

/// The injected faults one commit attempt may meet. A unit in production.
#[derive(Clone)]
pub(super) struct Faults {
    #[cfg(test)]
    state: std::sync::Arc<std::sync::Mutex<FaultState>>,
}

#[cfg(test)]
struct FaultState {
    failure: Option<IngressUowError>,
    serialization_failures: usize,
    fail_after_manifest: bool,
    ambiguous_commit: bool,
}

impl Faults {
    /// Read the task-local scopes. Call on the task that runs the attempt.
    pub(super) fn capture() -> Self {
        #[cfg(test)]
        {
            let failure = FAILURE
                .try_with(|failure| failure.borrow_mut().take())
                .ok()
                .flatten();
            let serialization_failures = SERIALIZATION_FAILURES
                .try_with(|remaining| remaining.replace(0))
                .unwrap_or(0);
            let state = FaultState {
                failure,
                serialization_failures,
                fail_after_manifest: FAIL_AFTER_MANIFEST
                    .try_with(|enabled| *enabled)
                    .unwrap_or(false),
                ambiguous_commit: AMBIGUOUS_COMMIT.try_with(|value| *value).unwrap_or(false),
            };
            Self {
                state: std::sync::Arc::new(std::sync::Mutex::new(state)),
            }
        }
        #[cfg(not(test))]
        Self {}
    }

    /// Put back the faults the attempt did not reach, so a later attempt or
    /// the test's own assertions still see them.
    pub(super) fn restore(&self) {
        #[cfg(test)]
        {
            let mut state = self.state.lock().expect("fault state");
            if let Some(failure) = state.failure.take() {
                let _ = FAILURE.try_with(|slot| *slot.borrow_mut() = Some(failure));
            }
            let remaining = std::mem::take(&mut state.serialization_failures);
            let _ = SERIALIZATION_FAILURES.try_with(|count| count.set(remaining));
        }
    }

    /// An injected failure, once.
    pub(super) fn take_failure(&self) -> Option<crate::ingress_uow::IngressUowError> {
        #[cfg(test)]
        {
            self.state.lock().expect("fault state").failure.take()
        }
        #[cfg(not(test))]
        None
    }

    /// Whether an injected serialization failure is due; consumes one.
    pub(super) fn consume_serialization_failure(&self) -> bool {
        #[cfg(test)]
        {
            let mut state = self.state.lock().expect("fault state");
            let due = state.serialization_failures > 0;
            state.serialization_failures = state.serialization_failures.saturating_sub(1);
            due
        }
        #[cfg(not(test))]
        false
    }

    pub(super) fn fail_after_manifest(&self) -> bool {
        #[cfg(test)]
        {
            self.state.lock().expect("fault state").fail_after_manifest
        }
        #[cfg(not(test))]
        false
    }

    /// Whether a successful commit is to be reported as of unknown outcome.
    pub(super) fn ambiguous_commit(&self) -> bool {
        #[cfg(test)]
        {
            self.state.lock().expect("fault state").ambiguous_commit
        }
        #[cfg(not(test))]
        false
    }
}

#[cfg(test)]
pub(crate) use injected::*;
#[cfg(test)]
mod injected {
    use crate::ingress_uow::IngressUowError;
    tokio::task_local! {
        pub static SERIALIZATION_FAILURES: std::cell::Cell<usize>;
        pub static AMBIGUOUS_COMMIT: bool;
        pub static FAIL_AFTER_MANIFEST: bool;
        pub static OBSERVED_CLASS: std::cell::Cell<Option<super::IngressDecisionClass>>;
        pub static FAILURE: std::cell::RefCell<Option<IngressUowError>>;
    }
}

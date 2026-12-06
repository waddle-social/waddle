//! Facade re-exporting durable XEP-0198 session authority from `waddle-sm`
//! and adapting [`PrincipalResolution`](crate::auth::session::PrincipalResolution)
//! to [`PrincipalStanding`](waddle_xmpp::stream_management::durable::PrincipalStanding).

use waddle_xmpp::stream_management::durable::PrincipalStanding;

use crate::auth::session::PrincipalResolution;

pub use waddle_sm::sm_authority::{
    bootstrap_durable_sm_owner_schema, check_durable_sm_mode, check_durable_sm_mode_env,
    decide_bind2, drain_legacy_sm_sessions, granted_resume_window, inline_results, plan_inline,
    AckSettlement, AdmissionAuthority, AdmissionError, AdmissionFrame, AdmissionRejection,
    AdmissionRequest, Bind2Decision, Bind2EnableOutcome, Bind2StreamManagement,
    CommittedObligation, DetachSnapshot, DetachedDurableSession, DurableDetachedRecipients,
    DurableSessionRecord, DurableSmError, DurableSmSelection, DurableSmStore, EnableError,
    EnableOperation, EnableRejection, EnableRequest, EnableResolution, EnabledCommit,
    FreshBindPermit, HydrationTail, InlineOutcomeUnknown, InlinePlan, InlineResumeAttempt,
    InlineResumeFailed, InlineResumeOutcome, InlineResumeRequest, InlineSession,
    InvalidDurableSmMode, LegacyDrainError, LegacyDrainReport, LifecycleError, LifecycleRejection,
    OwnerError, OwnerRejection, RecordedClaim, ResumeCandidate, ResumeError, ResumeOperation,
    ResumeRejection, ResumeRejectionReason, ResumeRequest, ResumeResolution, ResumedCommit,
    RetainedFrame, TerminalSession, DURABLE_SM_MODE_ENV,
};

/// How the stored principal reference of a resume candidate stands, from
/// the session authority's resolution of it. A storage failure is not a
/// standing: the caller fails the resume with
/// [`InlineResumeFailed::standing_unavailable`].
pub fn principal_standing(resolution: &PrincipalResolution) -> Option<PrincipalStanding> {
    match resolution {
        PrincipalResolution::Resolved(_) => Some(PrincipalStanding::Current),
        PrincipalResolution::Missing => Some(PrincipalStanding::Missing),
        PrincipalResolution::Mismatched => Some(PrincipalStanding::Diverged),
        PrincipalResolution::StorageError(_) => None,
    }
}

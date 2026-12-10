//! The notice a held lead's continue posts when its provider refused it in words of its own: the
//! session's provider warning, a refusal, in those words, so every client reads why the person's
//! answers did not go on; and the category a failed continue halts its run under. A failure the
//! provider gave no words for posts no notice. The failure itself stands.

use std::error::Error;

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::session::controls::events::{ProviderWarningSource, SessionNotice};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

impl ProviderSessions {
    /// Answers `failed`, why the continue of `session_id`'s held lead failed, once the session's
    /// provider warning carrying the provider's words is posted where `failed` is its refusal in
    /// words of its own, its answers given back or not; any other failure posts nothing, and a
    /// notice that could not be written is logged.
    pub(super) async fn answer_failed_continue(
        &self,
        session_id: SessionId,
        failed: ProviderSessionError,
    ) -> ProviderSessionError {
        let Some(text) = failed.provider_refusal().cloned() else {
            return failed;
        };
        let notice = SessionNotice::ProviderWarning {
            session_id,
            source: ProviderWarningSource::Refusal,
            text,
            details: None,
        };
        if let Err(error) = self
            .append_notice(session_id, notice, Vec::new(), None)
            .await
        {
            tracing::warn!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "the notice of a refused continue could not be posted"
            );
        }
        failed
    }
}

impl ProviderSessionError {
    /// The provider's own words where this is its refusal of a resume that it gave words for, its
    /// answers given back or not; `None` for any other failure.
    pub fn provider_refusal(&self) -> Option<&FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
        if let Some(Self::ResumeRefused {
            provider_failure_detail,
            ..
        }) = self.resume_refusal()
        {
            return provider_failure_detail.as_ref();
        }
        None
    }

    /// Whether the relaunch failed only after its provider carried the held lead's continue, so the
    /// lead runs on with its answers.
    pub fn is_after_carried_continue(&self) -> bool {
        matches!(self, Self::AfterCarriedContinue { .. })
    }

    /// The category a held lead's continue that failed with this halts its run under: none for the
    /// provider's refusal, which gives the answers back to the next continue, `providerFailure`
    /// where the provider failed to continue it, and `localPersistenceFailure` where a write of the
    /// daemon's own failed.
    pub fn continue_halt_category(&self) -> Option<RunFailureCategory> {
        if self.resume_refusal().is_some() {
            None
        } else if self.provider_failure().is_some() {
            Some(RunFailureCategory::ProviderFailure)
        } else {
            Some(RunFailureCategory::LocalPersistenceFailure)
        }
    }

    // The provider's refusal of a resume within this error, its answers given back or not, with
    // its words or without.
    fn resume_refusal(&self) -> Option<&Self> {
        if let Self::ContinueNotReleased { failed, .. } = self {
            return failed.resume_refusal();
        }
        matches!(self, Self::ResumeRefused { .. }).then_some(self)
    }

    // The provider's failure to continue within this error, its answers given back or not: no
    // driver answers its provider, its driver failed the continue, or the session holds no
    // conversation to continue.
    fn provider_failure(&self) -> Option<&Self> {
        if let Self::ContinueNotReleased { failed, .. } = self {
            return failed.provider_failure();
        }
        matches!(
            self,
            Self::Provider(_)
                | Self::Driver(_)
                | Self::NoConversation { .. }
                | Self::NotResumable(_)
        )
        .then_some(self)
    }
}

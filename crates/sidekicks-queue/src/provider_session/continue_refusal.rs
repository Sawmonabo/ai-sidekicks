//! Refusals after the queue has accepted a message or a held lead's answers.
//! A setup failure belongs to its run. A continuation has only its refusal notice.
//! The original failure still settles the run and the waiting items.

use std::error::Error;

use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::{ProviderWarningSource, SessionNotice};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{RecoveryOrigin, RecoveryTarget};

use super::errors::ProviderSessionError;
use super::{OpeningTarget, ProviderSessions};

impl ProviderSessions {
    /// Queue opens and hand-overs settle without returning the original refusal.
    /// A held lead's answers have their own settlement below.
    pub(crate) async fn open_queued(
        &self,
        session_id: SessionId,
        run_id: RunId,
        opening: Option<OpeningTarget<'_>>,
        origin: RecoveryOrigin,
    ) -> Result<(), ProviderSessionError> {
        let result = self.open(session_id, run_id, opening).await;
        if let Err(failed) = &result
            && let Some(ProviderSessionError::Driver(driver)) = failed.resume_refusal()
        {
            let target = match opening {
                Some(OpeningTarget::HandOver(..)) => RecoveryTarget::SwitchDestination,
                Some(OpeningTarget::Admitted(_) | OpeningTarget::Daemon(..)) | None => {
                    RecoveryTarget::Lead
                }
            };
            self.post_open_action(session_id, driver, target, origin)
                .await;
        }
        result
    }

    /// Show the action for an unsupervised opening, if the driver supplied one.
    pub(super) async fn post_open_action(
        &self,
        session_id: SessionId,
        driver: &DriverError,
        target: RecoveryTarget<'_>,
        origin: RecoveryOrigin,
    ) {
        if let Some(notice) = driver.recovery_notice(session_id, target, origin) {
            self.post_refusal(session_id, notice).await;
        }
    }

    /// Answers `failed`, why the continue of `session_id`'s held lead failed, once the session's
    /// provider warning is posted where `failed` is the provider's refusal, its answers given back
    /// or not. Keep a local recovery action separate from the provider's own words.
    /// Other failures post nothing. A failed notice write is logged.
    pub(super) async fn answer_failed_continue(
        &self,
        session_id: SessionId,
        failed: ProviderSessionError,
    ) -> ProviderSessionError {
        match failed.resume_refusal() {
            Some(ProviderSessionError::ResumeRefused {
                provider_failure_detail,
                ..
            }) => {
                self.post_refusal(
                    session_id,
                    SessionNotice::ProviderWarning {
                        session_id,
                        source: ProviderWarningSource::Refusal,
                        text: provider_failure_detail.clone(),
                        details: None,
                    },
                )
                .await
            }
            Some(ProviderSessionError::Driver(driver)) => {
                self.post_open_action(
                    session_id,
                    driver,
                    RecoveryTarget::Lead,
                    RecoveryOrigin::Continue,
                )
                .await;
            }
            _ => {}
        }
        failed
    }

    async fn post_refusal(&self, session_id: SessionId, notice: SessionNotice) {
        if let Err(error) = self
            .append_notice(session_id, notice, Vec::new(), None)
            .await
        {
            tracing::warn!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "the session's refusal notice could not be posted"
            );
        }
    }
}

impl ProviderSessionError {
    /// Whether the relaunch failed only after its provider carried the held lead's continue, so the
    /// lead runs on with its answers.
    pub fn is_after_carried_continue(&self) -> bool {
        matches!(self, Self::AfterCarriedContinue { .. })
    }

    /// The category a held lead's continue that failed with this halts its run under: none for the
    /// provider's refusal, which the session's notice carries, `providerFailure` where the
    /// provider failed to continue it, and `localPersistenceFailure` where a write of the daemon's
    /// own failed.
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
        match self {
            Self::ResumeRefused { .. } => Some(self),
            Self::Driver(driver) if driver.recovery_action().is_some() => Some(self),
            _ => None,
        }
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

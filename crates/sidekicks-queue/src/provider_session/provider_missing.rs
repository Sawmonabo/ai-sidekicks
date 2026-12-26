//! The `providerMissing` notice a start, or a run's admission, posts on its session when no driver
//! answers the session's provider, or the driver finds the provider not installed where the
//! session runs: no process started, and every client reads why from the notice. The start's own
//! failure stands, also when the session's history refuses the notice for any reason.

use std::error::Error;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::events::SessionNotice;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_session::directory::lookups::read_session_place;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::ProviderSessions;
use super::controls::NoticeWriteError;
use super::errors::ProviderSessionError;

impl ProviderSessions {
    /// Answers `failed`, why a start of `session_id` on `provider` failed or an admission of its
    /// run was refused, once the session's `providerMissing` notice is posted where `failed` says
    /// the provider is missing. A session that refuses the notice, whatever the refusal, still
    /// answers `failed`, with the refusal in the service log; any other failure of the post answers
    /// [`ProviderSessionError::ProviderMissingNotPosted`], carrying `failed` and that failure.
    pub(crate) async fn answer_failed_start(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
        failed: ProviderSessionError,
    ) -> ProviderSessionError {
        if !is_provider_missing(&failed) {
            return failed;
        }
        match self.post_provider_missing(session_id, provider).await {
            Ok(()) => failed,
            Err(posted) => ProviderSessionError::ProviderMissingNotPosted {
                session_id,
                start: Box::new(failed),
                posted,
            },
        }
    }

    // Posts the session's `providerMissing` notice, naming where it runs, in a write kept only
    // while the session has a directory row. A session that refuses it (gone since the start, or
    // its history rebuilt or damaged) takes none, and the refusal is logged at `warn`. Fails as
    // the read of its place fails or the notice's write does not run.
    async fn post_provider_missing(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let place = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(read_session_place(reader, &session_id)?)
            })
            .await?;
        let notice = SessionNotice::ProviderMissing {
            session_id,
            provider: provider.clone(),
            place,
        };
        match self
            .append_notice(session_id, notice, Vec::new(), None)
            .await
        {
            Ok(_sequence) => Ok(()),
            Err(NoticeWriteError::Refused(refusal)) => {
                tracing::warn!(
                    session_id = %session_id,
                    provider = provider.as_str(),
                    code = refusal.code.as_str(),
                    error = &*refusal as &(dyn Error + 'static),
                    "the session refused its provider-missing notice, so the start answers its own \
                     failure with no notice posted"
                );
                Ok(())
            }
            Err(failure @ NoticeWriteError::Emit(_)) => Err(Box::new(failure)),
        }
    }
}

// Whether a start failed because the session's provider is missing: no driver answers it, or its
// driver found no installed build of the bare command name it searched for. A typed path that does
// not run, or a build found that cannot start, is installed.
pub(super) fn is_provider_missing(failed: &ProviderSessionError) -> bool {
    matches!(
        failed,
        ProviderSessionError::Provider(refusal) if refusal.code == RefusalCode::ProviderNotFound
    ) || matches!(
        failed,
        ProviderSessionError::Driver(DriverError::ExecutableUnresolvable(unresolvable))
            if unresolvable.is_not_installed()
    )
}

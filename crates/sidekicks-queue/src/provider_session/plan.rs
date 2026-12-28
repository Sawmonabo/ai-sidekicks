//! Resolve the recipient's planning transcript at first delivery and after a transfer.

use std::error::Error;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{MessageText, PlanMessage};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::hand_over::{
    PLANNING_TRANSCRIPT_FILE_NAME, PlanningTranscript, transcript_path,
};
use sidekicks_session::create::hand_off::read_hand_off_by_session;
use sidekicks_session::create::transfer::read_admitted_seed;
use sidekicks_session::directory::lookups::read_session_place;
use sidekicks_session::queue_store::plan_message::{PlanPrompt, require_seed_destination};
use sidekicks_session::queue_store::session_takes_messages;
use sidekicks_std::file::publish_without_replacing::require_published_file;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

fn plan_failure<E: Error + Send + Sync + 'static>(
    session_id: SessionId,
) -> impl FnOnce(E) -> ProviderSessionError {
    move |cause| ProviderSessionError::Compose {
        session_id,
        cause: Box::new(cause),
    }
}

impl ProviderSessions {
    /// Verify the receiver before opening it and after resolving its mounted
    /// transcript. A pending provider switch can land while the seed waits.
    pub(crate) async fn seed_place(
        &self,
        session: SessionId,
        seed: &PlanMessage,
        provider: &ProviderId,
    ) -> Result<Option<Place>, ProviderSessionError> {
        let (record, place) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if !session_takes_messages(&snapshot, &session)? {
                    return Ok::<_, ProviderSessionError>((None, None));
                }
                Ok((
                    read_hand_off_by_session(&snapshot, session)?,
                    read_session_place(&snapshot, &session)?,
                ))
            })
            .await?;
        require_seed_destination(record.as_ref(), seed, provider)?;
        Ok(place)
    }

    /// The plan text survives a move unchanged. Rebuild its pointer on every
    /// opening and fail before sending if the retained file or mount is missing.
    pub(crate) async fn seed_words(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
        seed: &PlanMessage,
        prompt: &PlanPrompt,
    ) -> Result<(MessageText, Option<Place>), ProviderSessionError> {
        let PlanPrompt::Seed { markdown } = prompt else {
            return Err(ProviderSessionError::Compose {
                session_id,
                cause: "the stored plan has no hand-off text".into(),
            });
        };
        let place = self.seed_place(session_id, seed, provider).await?;
        let data = self.deps.data_folder.path();
        let file = session_storage_folder(data, &session_id).join(PLANNING_TRANSCRIPT_FILE_NAME);
        require_published_file(&file)
            .await
            .map_err(plan_failure(session_id))?;
        let path = self
            .provider_transcript_path(session_id, provider, &file, place.as_ref())
            .await?;
        let content = markdown
            .provider_words(&path)
            .map_err(plan_failure(session_id))?;
        Ok((content, place))
    }

    /// Only a relaunch of the recipient's lead can refresh a transferred plan's path.
    /// Fail before claiming any held answers if the local file or mount changed.
    pub(super) async fn planning_transcript(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
    ) -> Result<Option<PlanningTranscript>, ProviderSessionError> {
        let receipt = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(seed) = read_admitted_seed(&snapshot, session_id)? else {
                    return Ok::<_, ProviderSessionError>(None);
                };
                Ok(Some((seed, read_session_place(&snapshot, &session_id)?)))
            })
            .await?;
        let Some((seed, place)) = receipt.filter(|(seed, _)| &seed.provider == provider) else {
            return Ok(None);
        };
        let root = self.deps.data_folder.clone();
        let file = run_on_blocking_thread(move || seed.transcript(&root, session_id))
            .await
            .map_err(plan_failure(session_id))?;
        let path = self
            .provider_transcript_path(session_id, provider, &file, place.as_ref())
            .await?;
        PlanningTranscript::new(&path)
            .map(Some)
            .map_err(plan_failure(session_id))
    }

    async fn provider_transcript_path(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
        file: &Path,
        place: Option<&Place>,
    ) -> Result<PathBuf, ProviderSessionError> {
        let descriptor = self.deps.providers.descriptor(provider)?;
        transcript_path(
            self.deps.data_folder.path(),
            file,
            &self.deps.spawner,
            descriptor,
            place,
        )
        .await
        .map_err(plan_failure(session_id))
    }
}

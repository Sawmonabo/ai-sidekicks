//! One speech socket per recording, on the same sign-in and project as the session.

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::voice::{
    VoiceDictationFailure, VoiceDictationFailureReason, VoiceDictationKnownFailure,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::voice::recording::{RecordingRequest, Stop};
use sidekicks_provider::voice::{DictationLeg, VoiceProvider};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::git::worktree::reads::read_current_branch;
use sidekicks_workspace::working_folder::read_working_folder;
use std::error::Error;
use std::path::PathBuf;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::account::credentials::ClaudeSignInReading;
use crate::lifecycle::ClaudeDriver;
use crate::session::settings_file::{ClaudeSettingsSource, read_claude_setting};
use crate::spawn::environment::claude_text_variable;
use crate::spawn::launch::read_token_account_token;

mod keyterms;
mod language;
mod recording;
mod socket;

type Failure = Box<dyn Error + Send + Sync>;
const EXTRA_CA: &str = "NODE_EXTRA_CA_CERTS";

struct Connection {
    token: Zeroizing<String>,
    language: &'static str,
    hints: String,
    extra_ca: Option<PathBuf>,
}

impl VoiceProvider for ClaudeDriver {
    fn dictation(&self) -> Option<&dyn DictationLeg> {
        Some(self)
    }
}

impl DictationLeg for ClaudeDriver {
    fn entitled(&self, account: ProviderAccountId) -> BoxFuture<'_, Result<bool, DriverError>> {
        Box::pin(async move {
            let mode = self
                .sources
                .ports
                .provider_accounts
                .require_port()
                .map_err(|error| DriverError::Internal(error.into()))?
                .read_observed_auth_mode(account)
                .await
                .map_err(DriverError::Internal)?;
            Ok(!matches!(
                mode,
                Some(ProviderAuthMode::ApiKey | ProviderAuthMode::External)
            ))
        })
    }

    fn record(
        &self,
        mut request: RecordingRequest,
    ) -> BoxFuture<'_, Option<VoiceDictationFailure>> {
        Box::pin(async move {
            let mut stop = request.stop.clone();
            tokio::select! {
                biased;
                _=stop.wait_for(|signal|*signal==Stop::Cancel)=>None,
                result=async {
                    let start=Instant::now();
                    let connection=match tokio::select! {
                        () = recording::close_deadline(request.stop.clone()) =>
                            return Some(failure(VoiceDictationFailureReason::NotSent)),
                        reply = tokio::time::timeout(recording::SILENCE, self.speech_connection(&request))=>reply,
                    } {
                        Ok(Ok(Some(connection)))=>connection,
                        Ok(Ok(None))=>return Some(failure(VoiceDictationFailureReason::SignInRefused)),
                        Ok(Err(_))|Err(_)=>return Some(failure(VoiceDictationFailureReason::NotSent)),
                    };
                    recording::run(&mut request,connection,start).await
                }=>result,
            }
        })
    }
}

impl ClaudeDriver {
    async fn speech_connection(
        &self,
        request: &RecordingRequest,
    ) -> Result<Option<Connection>, Failure> {
        let account = &request.account;
        let environment = self.sources.account_environment(account).await?;
        let sealed =
            read_token_account_token(&self.sources.ports.provider_accounts, account).await?;
        let ClaudeSignInReading::Read(mut sign_in) =
            self.credentials.read(&environment, sealed.as_ref()).await
        else {
            return Ok(None);
        };
        if sealed.is_none()
            && sign_in
                .expires_at
                .is_some_and(|expiry| expiry <= jiff::Timestamp::now().as_millisecond() + 300_000)
        {
            if request
                .observer
                .read_for_dictation(account.clone())
                .await
                .is_ok()
            {
                if let ClaudeSignInReading::Read(fresh) =
                    self.credentials.read(&environment, None).await
                {
                    sign_in = fresh;
                }
            } else {
                tracing::warn!(
                    "dictation could not renew the account and will use its existing token"
                );
            }
        }
        let session = request.session;
        let guest = sidekicks_provider::wsl::session_guest(
            &self.sources.spawner,
            &self.sources.pool,
            &self.sources.command_search,
            &crate::DESCRIPTOR,
            session,
            account,
        )
        .await?;
        let folder = self
            .sources
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, Failure>(read_working_folder(reader, &session)?)
            })
            .await?;
        let mut language = request.language.clone();
        let mut branch = None;
        let mut extra_ca = claude_text_variable(&environment, EXTRA_CA).map(PathBuf::from);
        if let Some(path) = folder.working_folder.as_deref() {
            if folder
                .repository
                .as_ref()
                .is_some_and(|repo| repo.vcs_type == VcsType::Git)
            {
                match read_current_branch(&request.git, folder.place.as_ref(), path).await {
                    Ok(value) => branch = value,
                    Err(error) => {
                        tracing::warn!(%error,"could not read the branch for dictation hints");
                    }
                }
            }
            let config_folder = guest.as_deref().map_or_else(
                || {
                    crate::session::establishment::spawn_sources::claude_account_config_folder(
                        &environment,
                    )
                },
                |guest| {
                    guest.host_path(
                        &guest
                            .account
                            .as_ref()
                            .expect("the session has an account")
                            .local,
                    )
                },
            );
            let files = self
                .sources
                .read_settings_sources(config_folder, path, guest.as_deref())
                .await?;
            let select = |value: &serde_json::Value| value.as_str().map(str::to_owned);
            if let Some((source, value)) =
                read_claude_setting(&files.sources(), &["language"], select).await?
                && (language.is_none() || source == ClaudeSettingsSource::Managed)
            {
                language = Some(value);
            }
            // Project files must never redirect an account's bearer token through a new trust root.
            if let Some((ClaudeSettingsSource::Person | ClaudeSettingsSource::Managed, file)) =
                read_claude_setting(&files.sources(), &["env", EXTRA_CA], select).await?
            {
                let file = PathBuf::from(file);
                extra_ca = Some(match &guest {
                    Some(guest) => guest.host_path(&file),
                    None => file,
                });
            }
        }
        let name = folder
            .repository
            .as_ref()
            .filter(|repo| repo.is_project)
            .and_then(|repo| repo.repository_root.file_name())
            .and_then(|name| name.to_str());
        Ok(Some(Connection {
            token: sign_in.access_token,
            language: language::code(language.as_deref()),
            hints: keyterms::hints(name, branch.as_deref()),
            extra_ca,
        }))
    }
}

fn failure(reason: VoiceDictationFailureReason) -> VoiceDictationFailure {
    VoiceDictationFailure::Known(VoiceDictationKnownFailure { reason })
}

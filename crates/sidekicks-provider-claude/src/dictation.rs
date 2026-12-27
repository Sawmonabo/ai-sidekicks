//! One speech socket per recording, on the same sign-in and project as the session.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::voice::{
    VoiceDictationFailure, VoiceDictationFailureReason, VoiceDictationKnownFailure,
};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::voice::recording::{RecordingRequest, Stop};
use sidekicks_provider::voice::{DictationLeg, VoiceProvider};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::git::worktree::reads::read_current_branch;
use sidekicks_workspace::working_folder::read_working_folder;
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::account::credentials::{ClaudeSignInReading, INFERENCE_SCOPE};
use crate::account::verify_account_home;
use crate::lifecycle::ClaudeDriver;
use crate::session::establishment::spawn_sources::claude_account_config_folder;
use crate::session::ignored_settings::effective_setting_source;
use crate::session::process::ClaudeLaunchToken;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeSettingsReply, POLICY_SETTINGS_SOURCE, USER_SETTINGS_SOURCE,
};
use crate::spawn::arguments::USER_SETTING_SOURCES;
use crate::spawn::environment::claude_text_variable;
use crate::spawn::launch::control_only::{ClaudeShortProcess, isolated_read_arguments};
use crate::spawn::launch::read_token_account_token;

mod keyterms;
mod language;
mod recording;
mod socket;

const EXTRA_CA: &str = "NODE_EXTRA_CA_CERTS";

type Failure = Box<dyn Error + Send + Sync>;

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
                _ = stop.wait_for(|signal| *signal == Stop::Cancel) => None,
                result = async {
                    let start = Instant::now();
                    let connection = match tokio::select! {
                        () = recording::close_deadline(request.stop.clone()) =>
                            return Some(failure(VoiceDictationFailureReason::NotSent)),
                        reply = tokio::time::timeout(
                            recording::SILENCE,
                            self.speech_connection(&request),
                        ) => reply,
                    } {
                        Ok(Ok(Some(connection))) => connection,
                        Ok(Ok(None)) => {
                            return Some(failure(VoiceDictationFailureReason::SignInRefused));
                        }
                        Ok(Err(_)) | Err(_) => {
                            return Some(failure(VoiceDictationFailureReason::NotSent));
                        }
                    };
                    recording::run(&mut request, connection, start).await
                } => result,
            }
        })
    }
}

impl ClaudeDriver {
    async fn speech_connection(
        &self,
        request: &RecordingRequest,
    ) -> Result<Option<Connection>, Failure> {
        let account = &request.binding.account_id;
        let accounts = self.sources.ports.provider_accounts.require_port()?;
        let generation = request.binding.credential_generation;
        if accounts.read_credential_generation(account.clone()).await? != generation {
            return Ok(None);
        }
        let folders = self.sources.account_folders(account).await?;
        let environment = self
            .sources
            .account_process_environment(&folders, &[], &[])?;
        let sealed =
            read_token_account_token(&self.sources.ports.provider_accounts, account).await?;
        folders.verify().await?;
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
                folders.verify().await?;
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
        if !sign_in.scopes.iter().any(|scope| scope == INFERENCE_SCOPE) {
            return Ok(None);
        }
        let session = request.session;
        let guest = self
            .sources
            .read_guest(Some(session), Some(account))
            .await?;
        let folder = self
            .sources
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, Failure>(read_working_folder(reader, &session)?)
            })
            .await?;
        let mut branch = None;
        let path = folder.working_folder.as_deref();
        if let Some(path) = path
            && folder
                .repository
                .as_ref()
                .is_some_and(|repo| repo.vcs_type == VcsType::Git)
        {
            match read_current_branch(&request.git, folder.place.as_ref(), path).await {
                Ok(value) => branch = value,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "could not read the branch for dictation hints"
                    );
                }
            }
        }
        let mut extra_ca = claude_text_variable(&environment, EXTRA_CA).map(PathBuf::from);
        let settings = self
            .speech_settings(request, path, guest.as_ref(), &folders, environment)
            .await?;
        if accounts.read_credential_generation(account.clone()).await? != generation {
            return Ok(None);
        }
        verify_account_home(&self.sources.spawner, guest.as_deref(), &folders).await?;
        let mut language = request.language.as_deref();
        if let Some(value) = settings.effective_text("language")
            && (language.is_none()
                || matches!(
                    effective_setting_source(&settings, &["language"]),
                    Some((POLICY_SETTINGS_SOURCE, _))
                ))
        {
            language = Some(value);
        }
        // Project files must never redirect an account's bearer token through a new trust root.
        if let Some((USER_SETTINGS_SOURCE | POLICY_SETTINGS_SOURCE, value)) =
            effective_setting_source(&settings, &["env", EXTRA_CA])
            && let Some(file) = value.as_str().filter(|file| !file.is_empty())
        {
            extra_ca = Some(sidekicks_platforms::wsl::host_path(
                guest.as_ref().map(|guest| &guest.place),
                Path::new(file),
            ));
        }
        let name = folder
            .repository
            .as_ref()
            .filter(|repo| repo.is_project())
            .and_then(|repo| repo.repository_root.file_name())
            .and_then(|name| name.to_str());
        Ok(Some(Connection {
            token: sign_in.access_token,
            language: language::code(language),
            hints: keyterms::hints(name, branch.as_deref()),
            extra_ca,
        }))
    }

    async fn speech_settings(
        &self,
        request: &RecordingRequest,
        path: Option<&Path>,
        guest: Option<&Arc<GuestHome>>,
        folders: &ProviderAccountFolders,
        environment: Vec<(String, String)>,
    ) -> Result<ClaudeSettingsReply, Failure> {
        let account = &request.binding.account_id;
        let config = guest.map_or_else(
            || claude_account_config_folder(&environment),
            |guest| {
                guest
                    .account
                    .as_ref()
                    .expect("the session has an account")
                    .local
                    .clone()
            },
        );
        // A retained conversation can have a different configuration home from its payer.
        // A cleared language preference also needs a read without the old launch flag.
        if let Some(path) = path
            && let Some(parts) = self.composed_parts()
            && let Some(live) = parts.slots().live_after_transitions(request.session).await
            && let Some((payer, admission)) = live.account.admission()
            && &payer == account
            && live.account.is_launched_on(account)
            && &live.spawn_bound_legs.payer.folders == folders
            && live.spawn_bound_legs.working_directory.as_os_str() == path.as_os_str()
            && live.spawn_bound_legs.config_folder().as_ref() == Some(&config)
            && live.spawn_bound_legs.guest.as_ref().map(|home| &home.place)
                == guest.map(|home| &home.place)
            && (request.language.is_some() || live.spawn_bound_legs.language.is_none())
            && live.permission_mode.current_login(account).await
        {
            verify_account_home(&self.sources.spawner, guest.map(Arc::as_ref), folders).await?;
            let guard = admission.clone();
            let answer = live
                .channel
                .send_control_request_if(
                    ClaudeControlRequest::GetSettings {},
                    Some(Arc::new(move || guard.strong_count() > 0)),
                    None,
                )
                .await?;
            if admission.strong_count() == 0 || !parts.run_start.is_live(&live) {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
            }
            return Ok(ClaudeSettingsReply::read(answer.response.as_deref()));
        }
        let environment = match guest {
            Some(guest) => {
                self.sources
                    .account_read_environment(account, Some(guest))
                    .await?
            }
            None => environment,
        };
        let executable = self
            .launcher
            .resolve_session_build(
                &self.sources.command_search,
                &self.sources.home_folder,
                guest,
                environment,
            )
            .await?;
        let (working_folder, arguments) = match path {
            Some(path) => (
                path.to_owned(),
                self.launcher
                    .compose_isolated_read_arguments(&executable, None)
                    .await?,
            ),
            None => {
                // A missing or preparing workspace still needs account and managed settings.
                let (folder, managed) = self.launcher.prepare_control_read(&executable).await?;
                let mut arguments = isolated_read_arguments(managed, None);
                arguments.extend(USER_SETTING_SOURCES.map(str::to_owned));
                (folder, arguments)
            }
        };
        verify_account_home(&self.sources.spawner, guest.map(Arc::as_ref), folders).await?;
        let short = ClaudeShortProcess::start(
            &self.launcher,
            &executable,
            arguments,
            working_folder,
            Some(account.clone()),
            Some(ClaudeLaunchToken::for_account(folders.clone())),
            None,
        )
        .await?;
        Ok(short
            .read_settings(Instant::now() + recording::SILENCE, std::future::ready)
            .await?)
    }
}

fn failure(reason: VoiceDictationFailureReason) -> VoiceDictationFailure {
    VoiceDictationFailure::Known(VoiceDictationKnownFailure { reason })
}

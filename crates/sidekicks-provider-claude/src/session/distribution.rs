//! Claude Code file operations that must run beside the provider, using the distribution's
//! login, repository resolver, SDK and bun. The database and account sign-in stay on the host.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::wsl::{guest_environment, guest_folders};
use sidekicks_platforms::{
    PathRules, Spawner, check_private_run_folder, create_missing_private_folders,
};
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::{GuestFileServices, RuleFileRequest};
use sidekicks_provider::driver::session_control::PurgeSessionParams;
use sidekicks_provider::scratch_folder::provider_scratch_folder;
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_provider::wsl::{GuestHome, GuestTarget, guest_child_process, read_build};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::conversation_file::{
    ClaudeConversationOutline, ClaudeConversationReadError, read_claude_conversation_outline,
    read_local_outline,
};
use super::establishment::spawn_sources::ClaudeSpawnSources;
use super::purge::{ClaudePurgePlace, purge_claude_conversations};
use super::rules::FileRequest;
use super::state::LiveClaudeSession;
use crate::DESCRIPTOR;
use crate::agent_sdk::call::{AgentSdkRunError, ClaudeAgentSdkCalls};
use crate::agent_sdk::fork::{ClaudeForkError, ClaudeForkRequest, fork_claude_conversation};
use crate::delivery::requests::answers::read_claude_repository;
use crate::hooks::peer_send::check_registry;
use crate::live_sessions::names_socket;
use crate::mcp::config::publication::ConfigRequest;
use crate::mcp::config::trust::ProjectChange;
use crate::mcp::config::{ConfigProfile, check_person_paths};
use crate::spawn::environment::{
    ClaudeEnvironmentSources, claude_config_folder, claude_profile_places,
    compose_claude_scratch_folder,
};
use crate::spawn::launch::control_only::prepare_guest_control_folder;
use crate::spawn::launch::installed_build::has_local_managed_mcp_file;
use crate::spawn::own_setup::distribution;

impl ClaudeSpawnSources {
    /// The SDK probes the current installation in the conversation's original distribution.
    pub(crate) async fn live_sdk_guest(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<Option<Arc<GuestHome>>, DriverError> {
        let Some(guest) = &live.spawn_bound_legs.guest else {
            return Ok(None);
        };
        guest
            .with_current_command(&self.command_search, &DESCRIPTOR)
            .await
            .map(Some)
    }

    /// Reads a live conversation on its original home without changing the running process.
    pub(crate) async fn read_live_outline(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<Option<ClaudeConversationOutline>, ClaudeConversationReadError> {
        let guest = self
            .live_sdk_guest(live)
            .await
            .map_err(ClaudeConversationReadError::Distribution)?;
        read_claude_conversation_outline(
            &self.spawner,
            &self.agent_sdk,
            &live.spawn_bound_legs.spawn_environment,
            guest.as_deref(),
            &live.provider_session_id,
        )
        .await
    }
}

/// A read or edit against the distribution's own paths. No host environment travels with it.
#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    /// Refresh the distribution's settings, rules and links for this configuration home.
    HandOver {
        /// The account under which the conversation's configuration was created.
        account: ProviderAccountId,
        /// The current sign-in, or none for a transient file check.
        user: Option<ProviderAccountId>,
    },
    /// Return the checked personal file names from the same login as the provider.
    PersonalConfig(ConfigProfile),
    /// Verify or edit one declaration or project switch beside Claude Code.
    Mcp(ConfigRequest),
    /// Check whether this installation can open its administrator's MCP file.
    HasManagedMcpFile,
    /// Prepare the empty working folder for a turn whose launch checks policy separately.
    ControlFolder,
    /// Prepare the working folder and read its installation's MCP policy together.
    PrepareControlRead,
    /// List the original configuration owners whose sessions now use this sign-in.
    RetainedHomes(ProviderAccountId),
    /// Apply a host-verified attachment or switch decision on the disk of the launch.
    ProjectConfig {
        /// Original configuration owner, independent of the sign-in.
        account: ProviderAccountId,
        /// A launch selects the host it will use. Background refreshes use the login.
        profile: Option<ConfigProfile>,
        /// The action for this account.
        change: ProjectChange,
    },
    /// Stop refreshing this account's files on sign-out or removal.
    ForgetSetup(ProviderAccountId),
    /// Prepare the plugin command's working folder beside its installation.
    PluginScratch {
        /// The terminal configuration from this distribution's login.
        config: PathBuf,
        /// The scratch root used by the command's environment.
        root: PathBuf,
    },
    /// Resolve the project and worktree that supply settings.
    Repository(PathBuf),
    /// Compare a send target with the daemon's inbox, following local folder links.
    NamesSocket {
        /// The recipient without the address scheme.
        address: String,
        /// The daemon's socket in this distribution.
        socket: String,
    },
    /// Check a recipient against this distribution's live sessions.
    PeerSend {
        /// The caller's launch key in this server.
        child: Uuid,
        /// Accounts with a configuration folder in this distribution.
        accounts: Vec<ProviderAccountId>,
        /// The recipient as the hook saw it.
        to: String,
    },
    /// Carry deny and ask rules with their original, absolute Linux anchors.
    Deny {
        /// The session's working directory inside the distribution.
        working: PathBuf,
        /// The configuration folder the provider uses in this distribution.
        config: PathBuf,
    },
    /// Read the conversation's active chain with the installed SDK.
    Outline {
        /// The provider account's local configuration folder.
        home: PathBuf,
        /// The conversation to read.
        handle: String,
    },
    /// Ensure the SDK and its staging area before stopping a live session.
    PrepareFork,
    /// Copy one conversation through a provider message.
    Fork {
        /// The project that owns the conversation.
        project: PathBuf,
        /// The provider's original conversation id.
        source: String,
        /// The last message to include.
        entry: String,
        /// The new conversation's title.
        title: String,
        /// Size of the source conversation in bytes.
        bytes: u64,
    },
    /// Delete the session's conversations and their side files, including saved plan paths.
    Purge(PurgeSessionParams),
}

impl Request {
    /// Runs this operation through the server for this home, returning its answer or failure.
    pub(crate) async fn send<T: DeserializeOwned>(
        self,
        spawner: &Spawner,
        guest: &GuestHome,
    ) -> Result<T, DriverError> {
        if matches!(
            self,
            Self::NamesSocket { .. }
                | Self::PeerSend { .. }
                | Self::Mcp(_)
                | Self::HandOver { .. }
                | Self::HasManagedMcpFile
                | Self::ControlFolder
                | Self::PrepareControlRead
        ) {
            return RuleFileRequest::send_if_running(
                spawner,
                GuestTarget::Selected(guest),
                DESCRIPTOR.provider_id(),
                &FileRequest::Session(self, None),
            )
            .await?
            .ok_or_else(|| {
                crate::lifecycle::internal(io::Error::from(io::ErrorKind::NotConnected))
            });
        }
        RuleFileRequest::send(
            spawner,
            guest,
            DESCRIPTOR.provider_id(),
            &FileRequest::Session(self, guest.command.clone()),
        )
        .await
    }

    /// Opens no SDK for a repository read or an empty purge.
    pub(crate) async fn serve(
        self,
        services: GuestFileServices,
        command: Option<String>,
    ) -> io::Result<Value> {
        let spawner = &services.spawner;
        let folders = guest_folders(spawner)?;
        let data = &folders.data;
        let scratch = provider_scratch_folder(data);
        let environment = || {
            ClaudeEnvironmentSources {
                base_environment: guest_environment(spawner)?.snapshot(),
                reserved_names: &ReservedEnvironmentNames::of_providers(&[&DESCRIPTOR]),
                provider_scratch_folder: &scratch,
            }
            .compose_without_home(&[], &[])
            .map_err(io::Error::other)
        };
        match self {
            Self::PluginScratch { config, root } => {
                let login = guest_environment(spawner)?.snapshot();
                let current = claude_profile_places(&login, PathRules::Posix, &folders.login);
                if root.as_os_str() != scratch.as_os_str()
                    || current.config_folder.as_os_str() != config.as_os_str()
                {
                    return Err(io::Error::other(
                        "The distribution's Claude folders changed.",
                    ));
                }
                let folder = compose_claude_scratch_folder(&scratch, &config);
                tokio::task::spawn_blocking(move || {
                    create_missing_private_folders(&scratch)?;
                    check_private_run_folder(&scratch).map_err(io::Error::other)?;
                    create_missing_private_folders(&folder)?;
                    check_private_run_folder(&folder).map_err(io::Error::other)?;
                    serde_json::to_value(folder).map_err(io::Error::other)
                })
                .await?
            }
            Self::HandOver { account, user } => {
                serde_json::to_value(distribution::apply(spawner, &account, user).await?)
                    .map_err(io::Error::other)
            }
            Self::Mcp(request) => {
                let login = guest_environment(spawner)?.snapshot();
                let person = check_person_paths(data, &login, &folders.login).await?;
                request.serve(data, &person).await
            }
            Self::HasManagedMcpFile => Ok(Value::Bool(has_local_managed_mcp_file().await)),
            Self::ControlFolder => Ok(serde_json::to_value(
                prepare_guest_control_folder(data).await?,
            )?),
            Self::PrepareControlRead => Ok(serde_json::to_value((
                prepare_guest_control_folder(data).await?,
                has_local_managed_mcp_file().await,
            ))?),
            Self::PersonalConfig(profile) => {
                let login = guest_environment(spawner)?.snapshot();
                if profile != ConfigProfile::in_environment(&login, PathRules::Posix) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let files = check_person_paths(data, &login, &folders.login).await?;
                serde_json::to_value(files).map_err(io::Error::other)
            }
            Self::RetainedHomes(account) => {
                let owners = distribution::retained_homes(&account).await?;
                serde_json::to_value(owners).map_err(io::Error::other)
            }
            Self::ProjectConfig {
                account,
                profile,
                change,
            } => {
                distribution::project_config(spawner, &account, profile, change).await?;
                Ok(Value::Null)
            }
            Self::ForgetSetup(account) => {
                distribution::forget(&account).await;
                Ok(Value::Null)
            }
            Self::NamesSocket { address, socket } => {
                Ok(Value::Bool(names_socket(&address, &socket).await))
            }
            Self::PeerSend {
                child,
                accounts,
                to,
            } => {
                let caller = guest_child_process(child)?;
                let environment = guest_environment(spawner)?.snapshot();
                let person = claude_config_folder(&environment, PathRules::NATIVE);
                let mut folders: Vec<_> = person.into_iter().collect();
                for account in accounts {
                    let folder = home_path(data, &account);
                    if !folders.contains(&folder) {
                        folders.push(folder);
                    }
                }
                let answer = check_registry(&folders, caller.id(), &to).await;
                // A process reaped during the read can leave its pid to another session.
                tokio::task::spawn_blocking(move || caller.record())
                    .await??
                    .ok_or(io::ErrorKind::NotConnected)?;
                Ok(serde_json::to_value(answer)?)
            }
            Self::Repository(folder) => {
                let reading = read_claude_repository(&*services.repositories, &folder)
                    .await
                    .map_err(io::Error::other)?;
                Ok(serde_json::to_value(reading)?)
            }
            Self::Deny { working, config } => {
                use crate::delivery::requests::answers::claude_project_folder;
                use crate::session::rules::deny_list::read_claude_deny_list;
                use crate::session::settings_file::ClaudeSettingsSources;

                let home = &folders.login;
                let login = guest_environment(spawner)?.snapshot();
                let person = check_person_paths(data, &login, home).await?;
                let repository = read_claude_repository(&*services.repositories, &working)
                    .await
                    .map_err(io::Error::other)?;
                let rules = read_claude_deny_list(&ClaudeSettingsSources {
                    managed_settings_folder: DESCRIPTOR.managed_settings_folder().as_deref(),
                    project_folder: claude_project_folder(&working, repository.as_ref()),
                    home_folder: home,
                    person_settings_file: &person.user_settings,
                    config_folder: &config,
                    path_rules: PathRules::NATIVE,
                })
                .await
                .map_err(described)?;
                Ok(serde_json::to_value(rules)?)
            }
            Self::Outline { home, handle } => {
                let sdk = guest_sdk(&services).await?;
                note_build(sdk, spawner, command).await;
                let outline = read_local_outline(spawner, sdk, &environment()?, home, &handle)
                    .await
                    .map_err(described)?;
                Ok(serde_json::to_value(outline)?)
            }
            Self::PrepareFork => {
                let sdk = guest_sdk(&services).await?;
                note_build(sdk, spawner, command).await;
                sdk.ready().await.map_err(described)?;
                sdk.fork_work_folder().await?;
                Ok(Value::Null)
            }
            Self::Fork {
                project,
                source,
                entry,
                title,
                bytes,
            } => {
                let sdk = guest_sdk(&services).await?;
                note_build(sdk, spawner, command).await;
                let ready = sdk.ready().await.map_err(described)?;
                let fork = ClaudeForkRequest {
                    environment: environment()?,
                    work_folder: sdk.fork_work_folder().await?,
                    project_folder: project,
                    source_conversation_id: source,
                    entry_id: entry,
                    title,
                    source_bytes: bytes,
                };
                let answer = match fork_claude_conversation(
                    spawner,
                    &ready.bun,
                    &ready.module,
                    fork,
                )
                .await
                {
                    Ok(id) => Ok(id),
                    Err(ClaudeForkError::Run(AgentSdkRunError::Refused { message })) => {
                        Err(message)
                    }
                    Err(error) => return Err(described(error)),
                };
                Ok(serde_json::to_value(answer)?)
            }
            Self::Purge(params) => {
                let sdk = guest_sdk(&services).await?;
                let place = ClaudePurgePlace {
                    data_folder: data,
                    spawner,
                    environment: &environment()?,
                    provider_scratch_folder: &scratch,
                };
                purge_claude_conversations(&params, &place, || async {
                    note_build(sdk, spawner, command.clone()).await;
                    sdk.ready_for_delete().await
                })
                .await
                .map_err(described)?;
                Ok(Value::Null)
            }
        }
    }
}

fn described(error: impl std::error::Error + 'static) -> io::Error {
    io::Error::other(describe_error(&error))
}

async fn guest_sdk(services: &GuestFileServices) -> io::Result<&'static ClaudeAgentSdkCalls> {
    static SDK: OnceCell<ClaudeAgentSdkCalls> = OnceCell::const_new();
    SDK.get_or_try_init(|| async {
        let data = &guest_folders(&services.spawner)?.data;
        let bun = Arc::new(PortRegistration::new("guest bun"));
        bun.register(Arc::clone(&services.bun))
            .map_err(io::Error::other)?;
        Ok(ClaudeAgentSdkCalls::with_bun(data, bun))
    })
    .await
}

async fn note_build(sdk: &ClaudeAgentSdkCalls, spawner: &Spawner, command: Option<String>) {
    match read_build(spawner, &DESCRIPTOR, command).await {
        Ok(Some(build)) => {
            sdk.note_installed_version(&build.version_report(&DESCRIPTOR))
                .await;
        }
        Ok(None) => sdk.note_version_read_failure(&io::Error::from(io::ErrorKind::NotFound)),
        Err(error) => sdk.note_version_read_failure(&error),
    }
}

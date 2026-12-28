//! Each home answers through its own service. Only the rule folders Codex enables are sent to
//! the filesystem owner. A failed configuration read leaves the other homes and projects visible.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::rules::{
    ProviderProtectedPath, ProviderRuleEffect, ProviderStandingRule, ProviderStandingRuleId,
    ProviderStandingRuleRevokeOutcome,
};
use sidekicks_platforms::wsl::{guest_folders, process_path};
use sidekicks_platforms::{DirectoryIdentity, HeldFolder, PathRules, distribution_of};
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::account::credential_home::{check_managed_home, home_path};
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::contract::rules::{
    GuestFileServices, ProviderRules, RuleFileRequest, RuleProject, RuleReading, RuleRefusal,
    RuleRevoke, RuleSources,
};
use sidekicks_provider::port::permission_ask::ProviderRuleNotKeptError;
use sidekicks_provider::wsl::{GuestHome, GuestTarget};
use sidekicks_std::port_registration::PortRegistration;

use self::reading::{HomeReads, StandingRead};
use super::check::RuleChecker;
use super::listing::{
    CodexRuleAccountHome, CodexRuleListingSources, HomeRuleFolders, list_codex_standing_rules,
    revoke_listed_rule,
};
use super::loading::CodexRuleFolder;
use super::login::{GuestFolders, RuleLogin, guest_edit, guest_personal_home};
use super::protected_paths::{list_home_rows, push_once};
use super::{CodexProjectRuleFiles, CodexRulesError};
use crate::DESCRIPTOR;
use crate::config_read::CodexConfigRead;
use crate::config_read::permission_profiles::{CodexPermissionConfig, CodexPermissionRequirements};
use crate::config_read::roles::RoleHome;
use crate::delivery::asks::{CodexProjectRules, save_project_rule};
use crate::lifecycle::{CodexDriver, internal};
use crate::mcp::config::distribution::{ProjectReply, ProjectRequest};
use crate::plugins::accounts;
use crate::plugins::accounts::files::FileHomes;
use crate::plugins::files::{PluginFiles, PluginReading};
use crate::privacy::LaunchSettings;
use crate::service::home::{CodexHomeKind, CodexServiceKind, PersonalHome};
use crate::service::registry::personal_folder::read::{
    CODEX_ABSENT_FOLDER_READ_FOLDER, FolderReading, ReadFolderAction, check_guest_personal_folder,
};
use crate::service::registry::{CodexHomeResolver, personal_folder, switching_home};
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;

mod reading;

pub(super) struct HomeReplies<Config> {
    pub(super) home: CodexConfigRead<Config>,
    pub(super) projects: Vec<Option<CodexConfigRead<Config>>>,
}

struct RuleHome<Config> {
    replies: HomeReplies<Config>,
    requirements: CodexPermissionRequirements,
    selected: Option<FileHomes>,
    login: RuleLogin,
}

#[derive(Serialize, Deserialize)]
struct Files {
    command: Option<String>,
    homes: Vec<CodexRuleAccountHome>,
    projects: Vec<RuleProject>,
    folders: Vec<HomeRuleFolders>,
    place: Option<Place>,
}

#[derive(Serialize, Deserialize)]
enum Request {
    LaunchSettings {
        selected: PathBuf,
        destination: Option<PluginHome>,
        prepare: Option<(LaunchSettings, accounts::Publication)>,
    },
    AgentRoles(RoleHome, PathBuf, PathBuf),
    PersonalSkills(PathBuf),
    PluginRevision(PathBuf),
    PluginFiles {
        selected: PathBuf,
        stand_in: bool,
        files: PluginFiles,
    },
    Folder(ReadFolderAction),
    Mcp(ProjectRequest),
    List(Files),
    Revoke(Files, ProviderStandingRuleId),
    Project {
        command: Option<String>,
        personal: PathBuf,
        home_folder: PathBuf,
        codex_home: PathBuf,
        edit: ProjectEdit,
    },
}

// A guest may edit only its own selected service directory, never a supplied path.
#[derive(Serialize, Deserialize)]
enum PluginHome {
    Account(ProviderAccountId),
    Switching,
}

impl PluginHome {
    fn path(&self, data: &Path) -> PathBuf {
        match self {
            Self::Account(id) => home_path(data, id),
            Self::Switching => switching_home(data),
        }
    }
}

fn changed_settings() -> CodexError {
    CodexError::Transport {
        detail: "Codex's selected settings changed.".to_owned(),
        cause: None,
    }
}

// Reused services keep their original storage but their current launch
// may have selected a newer login than the registry's initial one.
fn selected_folder(guest: &GuestHome, personal: &Path) -> Result<PathBuf, CodexError> {
    let selected = PathBuf::from(process_path(personal));
    if guest.host_path(&selected) != personal {
        return Err(changed_settings());
    }
    Ok(selected)
}

async fn running_guest<T: DeserializeOwned>(
    services: &CodexServiceDependencies,
    guest: &GuestHome,
    request: Request,
) -> Result<T, CodexError> {
    RuleFileRequest::send_if_running(
        &services.spawner,
        GuestTarget::Selected(guest),
        DESCRIPTOR.provider_id(),
        &request,
    )
    .await
    .map_err(CodexError::Driver)?
    .ok_or_else(changed_settings)
}

impl CodexDriver {
    /// Query the conversation's existing directory on the selected running channel.
    pub(crate) async fn guest_agent_roles(
        &self,
        guest: &Arc<GuestHome>,
        home: RoleHome,
    ) -> Result<std::collections::BTreeMap<String, String>, CodexError> {
        let selected = personal_folder(guest);
        let services =
            self.registry
                .distribution_dependencies(Arc::clone(guest), selected.clone(), None);
        let request = Request::AgentRoles(home, selected, guest.user_home.clone());
        running_guest(&services, guest, request).await
    }

    /// Read only the revision in the distribution that supplied the watch.
    pub(crate) async fn guest_plugin_revision(
        &self,
        guest: &Arc<GuestHome>,
    ) -> Result<Option<u64>, CodexError> {
        let selected = personal_folder(guest);
        let services =
            self.registry
                .distribution_dependencies(Arc::clone(guest), selected.clone(), None);
        running_guest(&services, guest, Request::PluginRevision(selected)).await
    }
}

impl LaunchSettings {
    /// Only the independent terminal service loads its own file without a daemon
    /// override. A transient personal read must retain opt-outs through config fallback.
    pub(crate) async fn for_launch(
        service: &CodexService,
        personal: &Path,
    ) -> Result<Self, CodexError> {
        if service.home().kind == CodexHomeKind::PersonalFolder
            && service.kind() != CodexServiceKind::Transient
        {
            return Ok(Self::default());
        }
        service.check_personal_home()?;
        let services = service.dependencies();
        let managed = accounts::managed(service, personal);
        let Some(guest) = &services.guest else {
            let default_home =
                if managed && let PersonalHome::Native(homes) = &services.personal_home {
                    let (selected, is_default) = homes.terminal_folder();
                    if selected.codex_home != personal {
                        return Err(changed_settings());
                    }
                    is_default
                } else {
                    false
                };
            return Self::on_disk(
                &services.data_folder,
                personal,
                managed,
                default_home,
                services.personal_home.native_home(),
            )
            .await
            .map_err(|error| CodexError::Driver(internal(error)));
        };
        let mut settings: Self = Self::in_guest(service, personal, guest, None).await?;
        // Login refreshes plugin caches by default. A credential-only guest must
        // leave the Windows account's plugins and caches to its Windows service.
        settings.restrictions.no_plugins |= service.uses_mounted_home();
        Ok(settings)
    }

    /// Compare the original denials and transferable entries, including removed
    /// approvals and missing settings. Ignore unrelated personal preferences.
    pub(crate) async fn verify(&self, service: &CodexService) -> Result<(), CodexError> {
        let personal = service.launch_personal_home();
        let current = Self::for_launch(service, &personal).await?;
        if current != *self {
            return Err(changed_settings());
        }
        if accounts::managed(service, &personal) {
            service.verify_plugin_home().await?;
        }
        service.check_personal_home()
    }

    /// Dispatch once to the selected running guest. An interrupted write is not replayed.
    pub(crate) async fn in_guest<T: DeserializeOwned>(
        service: &CodexService,
        personal: &Path,
        guest: &GuestHome,
        prepare: Option<(&Self, accounts::Publication)>,
    ) -> Result<T, CodexError> {
        let selected = selected_folder(guest, personal)?;
        let destination = if accounts::managed(service, personal) {
            let check = service.launch_check().ok_or_else(changed_settings)?;
            let (_, path) = service
                .selected_home_path(&check.folders)
                .ok_or_else(changed_settings)?;
            let target = service
                .home()
                .provider_account_id()
                .cloned()
                .map_or(PluginHome::Switching, PluginHome::Account);
            if check.is_withdrawn()
                || PathRules::NATIVE.posix_form(&target.path(&guest.data)) != path
            {
                return Err(changed_settings());
            }
            Some(target)
        } else {
            None
        };
        let request = service.read_selected_guest(
            personal,
            running_guest(
                service.dependencies(),
                guest,
                Request::LaunchSettings {
                    selected,
                    destination,
                    prepare: prepare.map(|(settings, scope)| (settings.clone(), scope)),
                },
            ),
        );
        if prepare.is_none() {
            return request.await;
        }
        // Dropping the stream cancels guest dispatch and its pending publication.
        // A write already past that point is never replayed on a lost reply.
        tokio::select! {
            biased;
            () = service.plugin_withdrawal().cancelled() => Err(changed_settings()),
            result = request => result,
        }
    }
}

impl CodexService {
    /// Only the live distribution may inspect its personal skill folder.
    pub(crate) async fn has_personal_skills(&self, personal: &Path) -> Result<bool, CodexError> {
        if let Some(guest) = &self.dependencies().guest {
            let selected = selected_folder(guest, personal)?;
            return self
                .read_selected_guest(
                    personal,
                    running_guest(
                        self.dependencies(),
                        guest,
                        Request::PersonalSkills(selected),
                    ),
                )
                .await;
        }
        tokio::fs::try_exists(personal.join("skills"))
            .await
            .map_err(|error| CodexError::Driver(internal(error)))
    }
}

impl ProjectRequest {
    /// A project edit and its observation use the selected service's live distribution.
    /// A disconnect during publication leaves the result unknown.
    pub(crate) async fn send(
        self,
        services: &CodexServiceDependencies,
        guest: &GuestHome,
    ) -> Result<ProjectReply, CodexError> {
        RuleFileRequest::send_if_running(
            &services.spawner,
            GuestTarget::Selected(guest),
            DESCRIPTOR.provider_id(),
            &Request::Mcp(self),
        )
        .await
        .map_err(CodexError::Driver)?
        .ok_or_else(|| CodexError::Transport {
            detail: "The distribution disconnected during a project configuration change."
                .to_owned(),
            cause: None,
        })
    }
}

impl PluginFiles {
    /// Use the terminal service's own disk, even when borrowing a service that can boot WSL.
    /// Fail on a changed selection or disconnected distribution.
    pub(crate) async fn read(self, service: &CodexService) -> Result<PluginReading, DriverError> {
        let services = service.dependencies();
        let home = &service.home().codex_home;
        let Some(guest) = &services.guest else {
            return self.on_disk(home).await.map_err(internal);
        };
        let personal = service.launch_personal_home();
        let request = Request::PluginFiles {
            selected: selected_folder(guest, &personal)?,
            stand_in: *home != personal,
            files: self,
        };
        running_guest(services, guest, request)
            .await
            .map_err(DriverError::from)
    }
}

impl ReadFolderAction {
    /// Inspect or maintain the service's temporary home through the selected distribution.
    /// Cleanup never wakes it. A later preparation removes anything left after a disconnect.
    pub(crate) async fn apply(
        self,
        services: &CodexServiceDependencies,
        guest: Option<&GuestHome>,
    ) -> Result<Option<FolderReading>, CodexError> {
        let Some(guest) = guest else {
            return self
                .on_disk(&services.data_folder, None)
                .await
                .map_err(|error| CodexError::Transport {
                    detail: "The Codex settings folder could not be prepared.".to_owned(),
                    cause: Some(Box::new(error)),
                });
        };
        if let Self::Present(folder) | Self::Selection(folder) | Self::Terminal(folder) = &self
            && !distribution_of(&guest.host_path(folder)).is_some_and(|translated| {
                translated.distro == guest.place.distro.as_str()
                    && Some(translated.linux_path.as_str()) == folder.to_str()
            })
        {
            return Err(CodexError::Transport {
                detail: "The distribution's Codex folder cannot be addressed.".to_owned(),
                cause: None,
            });
        }
        // Selection always follows a folder lookup. A borrowed service may have
        // permission to boot this distribution, but a recheck never does.
        if matches!(self, Self::Selection(_)) {
            return running_guest(services, guest, Request::Folder(self)).await;
        }
        let retire = matches!(self, Self::Retire);
        let request = Request::Folder(self);
        let provider = DESCRIPTOR.provider_id();
        if retire {
            Ok(RuleFileRequest::send_if_running(
                &services.spawner,
                GuestTarget::Selected(guest),
                provider,
                &request,
            )
            .await
            .map_err(CodexError::Driver)?
            .flatten())
        } else {
            RuleFileRequest::send(&services.spawner, guest, provider, &request)
                .await
                .map_err(CodexError::Driver)
        }
    }
}

/// A single grant or removal in the project folders of one distribution.
#[derive(Serialize, Deserialize)]
pub(crate) enum ProjectEdit {
    /// Write the grant into all attached folders.
    Grant {
        /// Guest paths of the attached projects.
        project_folders: Vec<PathBuf>,
        /// The approval to remember in each project.
        rule: ProviderAskRule,
    },
    /// Remove only the requested rule from folders enabled by Codex.
    Revoke {
        /// Active layers from a single Codex settings read.
        rule_folders: Vec<CodexRuleFolder>,
        /// The project whose rule is being removed.
        project_folder: PathBuf,
        /// The exact rule to remove.
        rule: ProviderAskRule,
    },
}

impl ProjectEdit {
    /// Use the account home and project paths as the guest service sees them.
    pub(crate) async fn send(
        self,
        service: &CodexService,
        guest: &GuestHome,
    ) -> Result<(), DriverError> {
        let home =
            sidekicks_platforms::distribution_of(&service.home().codex_home).ok_or_else(|| {
                internal(io::Error::other(
                    "the guest service has no distribution home",
                ))
            })?;
        service.check_personal_home()?;
        // All layers of a project revoke come from the same config/read.
        let login = match &self {
            Self::Revoke { rule_folders, .. } => {
                rule_folders.iter().find_map(|layer| layer.login.clone())
            }
            Self::Grant { .. } => None,
        };
        let command = service
            .dependencies()
            .command_search
            .override_for(
                &DESCRIPTOR.provider_id(),
                Some(&Place::Wsl(guest.place.clone())),
            )
            .await?;
        let request = Request::Project {
            command,
            personal: selected_folder(guest, &service.launch_personal_home())?,
            home_folder: guest.user_home.clone(),
            codex_home: PathBuf::from(home.linux_path),
            edit: self,
        };
        guest_edit(login.iter(), async {
            running_guest(service.dependencies(), guest, request)
                .await
                .map_err(DriverError::from)
        })
        .await
    }
}

impl ProviderRules for CodexDriver {
    fn path_enforcement(&self) -> &'static str {
        "Codex's filesystem denies are enforced by the platform sandbox, so they hold at the four levels below YOLO. YOLO is Codex's Full Access, which runs no sandbox, so nothing is blocked there."
    }

    fn rule_effect(&self) -> ProviderRuleEffect {
        ProviderRuleEffect::NewConversations
    }

    fn list_standing_rules(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderStandingRule>, DriverError>> {
        Box::pin(async move {
            let mut read = StandingRead::new(&self.registry, &sources).await?;
            loop {
                let files = read.files(&self.project_rules.home_folder).await?;
                let result = files
                    .list_in_place(&sources, &self.project_rules.checker)
                    .await;
                // Deduplication depends on all readers. Rebuild only if at least one
                // account withdrew during a check. Removed accounts never reenter.
                if !read.lost_account() {
                    let mut listed = result?;
                    listed.ignored.extend(read.ignored);
                    return Ok(listed);
                }
            }
        })
    }

    fn revoke_standing_rule(
        &self,
        sources: RuleSources,
        id: ProviderStandingRuleId,
    ) -> BoxFuture<'_, Result<RuleRevoke, DriverError>> {
        Box::pin(async move {
            let mut read = StandingRead::new(&self.registry, &sources).await?;
            let files = read.files(&self.project_rules.home_folder).await?;
            let result = if files.homes.is_empty() {
                ProviderStandingRuleRevokeOutcome::AlreadyAbsent
            } else if let Some(guest) = &sources.guest {
                let request = Request::Revoke(files, id);
                guest_edit(
                    read.logins(),
                    RuleFileRequest::send(
                        &sources.spawner,
                        guest,
                        DESCRIPTOR.provider_id(),
                        &request,
                    ),
                )
                .await?
            } else {
                files.revoke(&id, &self.project_rules.checker).await?
            };
            Ok(RuleRevoke::from_read(result, &read.ignored))
        })
    }

    fn list_protected_paths(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderProtectedPath>, DriverError>> {
        Box::pin(async move {
            let mut pending = Vec::new();
            let mut ignored = Vec::new();
            let listing = CodexRuleListingSources {
                account_homes: &[],
                projects: &sources.projects,
                place: sources.place.as_ref(),
                path_rules: if sources.guest.is_some() {
                    PathRules::Posix
                } else {
                    PathRules::NATIVE
                },
            };
            // Session permissions include the independent personal denies even when
            // a managed user layer supplies all of the person's standing rules.
            let reads = HomeReads::new(&self.registry, &sources).await?;
            for account in sources.accounts.iter().map(Some).chain([None]) {
                if let Some(ready) = reads
                    .read::<CodexPermissionConfig>(account, &mut ignored, true)
                    .await
                {
                    let mut paths = Vec::new();
                    list_home_rows(&mut paths, &listing, &ready.replies, &ready.requirements)
                        .map_err(internal)?;
                    pending.push((account, ready.login, paths));
                }
            }
            let mut rows = Vec::new();
            reads.accept(&mut pending, &mut ignored).await?;
            for (_, _, paths) in pending {
                for path in paths {
                    push_once(&mut rows, path);
                }
            }
            Ok(RuleReading { rows, ignored })
        })
    }
}

impl Files {
    async fn list_in_place(
        self,
        sources: &RuleSources,
        checker: &RuleChecker,
    ) -> Result<RuleReading<ProviderStandingRule>, DriverError> {
        if self.homes.is_empty() {
            Ok(RuleReading {
                rows: Vec::new(),
                ignored: Vec::new(),
            })
        } else if let Some(guest) = &sources.guest {
            RuleFileRequest::send(
                &sources.spawner,
                guest,
                DESCRIPTOR.provider_id(),
                &Request::List(self),
            )
            .await
        } else {
            self.list(checker).await.map_err(internal)
        }
    }

    fn bind_login(&mut self, services: &GuestFileServices) -> io::Result<RuleChecker> {
        for layer in self.folders.iter_mut().flat_map(|home| {
            home.home
                .iter_mut()
                .chain(home.projects.iter_mut().flatten())
        }) {
            layer.bind_login(&services.spawner)?;
        }
        Ok(RuleChecker::Guest {
            spawner: services.spawner.clone(),
            command: self.command.take(),
        })
    }

    fn sources(&self) -> CodexRuleListingSources<'_> {
        CodexRuleListingSources {
            account_homes: &self.homes,
            projects: &self.projects,
            place: self.place.as_ref(),
            path_rules: PathRules::NATIVE,
        }
    }

    async fn list(
        &self,
        checker: &RuleChecker,
    ) -> Result<RuleReading<ProviderStandingRule>, CodexRulesError> {
        list_codex_standing_rules(&self.sources(), &self.folders, checker).await
    }

    async fn revoke(
        &self,
        id: &ProviderStandingRuleId,
        checker: &RuleChecker,
    ) -> Result<ProviderStandingRuleRevokeOutcome, RuleRefusal> {
        revoke_listed_rule(&self.sources(), &self.folders, id, checker)
            .await
            .map_err(|error| {
                if matches!(error, CodexRulesError::RuleInUneditedFile { .. }) {
                    return RuleRefusal::Uneditable;
                }
                if let CodexRulesError::RevokeRefused { reason, .. } = error {
                    return RuleRefusal::EditRejected(reason);
                }
                RuleRefusal::Refused(read_provider_words(&error.to_string()).map_or_else(
                    || "Codex could not revoke this rule.".into(),
                    |text| text.as_str().to_owned(),
                ))
            })
    }
}

/// Read personal settings locally or manage the distribution's Codex rule files.
pub fn serve_rule_files(
    services: GuestFileServices,
    input: Value,
) -> BoxFuture<'static, io::Result<Result<Value, RuleRefusal>>> {
    Box::pin(async move {
        match serde_json::from_value(input)? {
            Request::LaunchSettings {
                selected,
                destination,
                prepare,
            } => {
                let GuestFolders {
                    home: user,
                    personal,
                    is_default,
                } = guest_personal_home(&services.spawner)?;
                if check_guest_personal_folder(&selected, &personal).is_err() {
                    return Ok(Ok(Value::Null));
                }
                let folders = guest_folders(&services.spawner)?;
                let mut settings = LaunchSettings::on_disk(
                    &folders.data,
                    &personal,
                    destination.is_some(),
                    is_default,
                    Some(&user),
                )
                .await?;
                let target = if let Some(destination) = destination {
                    let data = folders.data.clone();
                    let path = destination.path(&data);
                    Some(
                        sidekicks_std::file::bounded_read::read_within_ceiling(
                            &path,
                            move |folder| {
                                if let PluginHome::Account(id) = &destination
                                    && !check_managed_home(&data, id, folder, Some(&DESCRIPTOR))?
                                {
                                    return Err(io::ErrorKind::NotFound.into());
                                }
                                let held = HeldFolder::open_stored(&data, folder)?;
                                let identity = DirectoryIdentity::read(folder)?;
                                held.require_identity(folder, identity)?;
                                accounts::has_account_config(&held, folder)?;
                                Ok((folder.to_owned(), held, identity))
                            },
                        )
                        .await?,
                    )
                } else {
                    None
                };
                settings.destination = target.as_ref().map(|(_, _, id)| *id);
                if let Some((expected, scope)) = prepare {
                    if settings != expected {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    let (home, held, identity) = target.ok_or(io::ErrorKind::InvalidInput)?;
                    let runtime = folders.clone();
                    let original = personal.clone();
                    let original_user = user.clone();
                    let data = runtime.data.clone();
                    let published = accounts::prepare_on_disk(
                        &home,
                        held,
                        (&settings, scope),
                        &data,
                        &personal,
                        Some(&user),
                        move |held, home| {
                            runtime.verify()?;
                            let current = guest_personal_home(&services.spawner)?;
                            if current.home != original_user || current.is_default != is_default {
                                return Err(io::ErrorKind::InvalidData.into());
                            }
                            check_guest_personal_folder(&original, &current.personal)?;
                            held.require_identity(home, identity)
                        },
                    )
                    .await
                    .map_err(io::Error::other)?;
                    return Ok(Ok(serde_json::to_value(published)?));
                }
                Ok(Ok(serde_json::to_value(settings)?))
            }
            Request::AgentRoles(home, selected, user) => {
                let folders = guest_folders(&services.spawner)?;
                let verify = || {
                    folders.verify()?;
                    let current = guest_personal_home(&services.spawner)?;
                    check_guest_personal_folder(&user, &current.home)?;
                    check_guest_personal_folder(&selected, &current.personal)
                };
                verify()?;
                let roles = crate::config_read::roles::read_roles(
                    &folders.data,
                    home,
                    selected.clone(),
                    user.clone(),
                )
                .await?;
                verify()?;
                Ok(Ok(serde_json::to_value(roles)?))
            }
            Request::PluginFiles {
                selected,
                stand_in,
                files,
            } => {
                let folders = guest_folders(&services.spawner)?;
                let current = guest_personal_home(&services.spawner)?;
                let present = ReadFolderAction::Present(selected.clone())
                    .on_disk(&folders.data, Some((current.personal, current.is_default)))
                    .await?;
                if present.is_none() != stand_in {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let home = if stand_in {
                    folders.data.join(CODEX_ABSENT_FOLDER_READ_FOLDER)
                } else {
                    selected.clone()
                };
                let reply = files.on_disk(&home).await?;
                folders.verify()?;
                check_guest_personal_folder(
                    &selected,
                    &guest_personal_home(&services.spawner)?.personal,
                )?;
                Ok(Ok(serde_json::to_value(reply)?))
            }
            Request::PluginRevision(selected) => {
                let personal = guest_personal_home(&services.spawner)?.personal;
                check_guest_personal_folder(&selected, &personal)?;
                let folders = guest_folders(&services.spawner)?;
                if sidekicks_provider::installation::UpdateSource::is_managed_native_profile(
                    &folders.data,
                    &personal.join(crate::config_read::CODEX_CONFIG_FILE_NAME),
                )
                .await?
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                let revision = accounts::revision(&personal)
                    .await
                    .map_err(io::Error::other)?;
                Ok(Ok(serde_json::to_value(revision)?))
            }
            Request::PersonalSkills(selected) => {
                let personal = guest_personal_home(&services.spawner)?.personal;
                if check_guest_personal_folder(&selected, &personal).is_err() {
                    return Ok(Ok(Value::Null));
                }
                Ok(Ok(serde_json::to_value(
                    tokio::fs::try_exists(personal.join("skills")).await?,
                )?))
            }
            Request::Mcp(request) => {
                let folders = guest_folders(&services.spawner)?;
                let personal = guest_personal_home(&services.spawner)?.personal;
                let reply = request.on_disk(&folders.data, Some(&personal)).await;
                Ok(Ok(serde_json::to_value(reply)?))
            }
            Request::Folder(action) => {
                let folders = guest_folders(&services.spawner)?;
                let user = guest_personal_home(&services.spawner)?;
                let selected = action
                    .on_disk(&folders.data, Some((user.personal, user.is_default)))
                    .await?;
                Ok(Ok(serde_json::to_value(selected)?))
            }
            Request::Project {
                command,
                personal,
                home_folder,
                codex_home,
                edit,
            } => {
                let login = RuleLogin::guest(personal, &services.spawner)?;
                let port = Arc::new(PortRegistration::new("repository reader"));
                port.register(services.repositories)
                    .map_err(io::Error::other)?;
                let files = CodexProjectRuleFiles {
                    checker: RuleChecker::Guest {
                        spawner: services.spawner.clone(),
                        command,
                    },
                    home_folder,
                    repositories: port,
                };
                match edit {
                    ProjectEdit::Grant {
                        project_folders,
                        rule,
                    } => {
                        let rules: Arc<dyn CodexProjectRules> = Arc::new(files);
                        match save_project_rule(&rules, &codex_home, login, &project_folders, &rule)
                            .await
                        {
                            Ok(()) => {}
                            Err(ProviderRuleNotKeptError::Rejected(rejection)) => {
                                return Ok(Err(RuleRefusal::GrantRejected(rejection)));
                            }
                            Err(error) => return Err(io::Error::other(error)),
                        }
                    }
                    ProjectEdit::Revoke {
                        mut rule_folders,
                        project_folder,
                        rule,
                    } => {
                        for folder in &mut rule_folders {
                            folder.bind_login(&services.spawner)?;
                        }
                        files
                            .revoke(&rule_folders, &codex_home, &project_folder, &rule)
                            .await
                            .map_err(io::Error::other)?;
                    }
                }
                Ok(Ok(Value::Null))
            }
            Request::List(mut files) => {
                let checker = files.bind_login(&services)?;
                Ok(Ok(serde_json::to_value(
                    files.list(&checker).await.map_err(io::Error::other)?,
                )?))
            }
            Request::Revoke(mut files, id) => {
                let checker = files.bind_login(&services)?;
                match files.revoke(&id, &checker).await {
                    Ok(outcome) => Ok(Ok(serde_json::to_value(outcome)?)),
                    Err(refusal) => Ok(Err(refusal)),
                }
            }
        }
    })
}

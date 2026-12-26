//! Each home answers through its own service. Only the rule folders Codex enables are sent to
//! the filesystem owner. A failed configuration read leaves the other homes and projects visible.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::rules::{
    ProviderIgnoredSettings, ProviderProtectedPath, ProviderRuleEffect, ProviderStandingRule,
    ProviderStandingRuleId, ProviderStandingRuleRevokeOutcome,
};
use sidekicks_platforms::wsl::{guest_environment, guest_folders};
use sidekicks_platforms::{PathRules, distribution_of};
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::contract::error::{DriverError, read_provider_words};
use sidekicks_provider::driver::contract::rules::{
    GuestFileServices, ProviderRules, RuleFileRequest, RuleProject, RuleReading, RuleRefusal,
    RuleRevoke, RuleSources,
};
use sidekicks_provider::wsl::{GuestHome, GuestTarget, user_home};
use sidekicks_std::port_registration::PortRegistration;

use super::listing::{
    CodexRuleAccountHome, CodexRuleListingSources, HomeRuleFolders, list_codex_standing_rules,
    revoke_listed_rule,
};
use super::loading::{CodexRuleFolder, codex_rule_folders};
use super::protected_paths::list_home_rows;
use super::{CodexProjectRuleFiles, CodexRulesError, RULE_EVALUATION_TIME_LIMIT};
use crate::DESCRIPTOR;
use crate::config_read::permission_profiles::{CodexPermissionConfig, CodexPermissionRequirements};
use crate::config_read::{CodexConfigRead, read_codex_config, read_codex_requirements};
use crate::delivery::asks::{CodexProjectRules, save_project_rule};
use crate::lifecycle::{CodexDriver, internal};
use crate::mcp::config::distribution::{ProjectReply, ProjectRequest};
use crate::privacy::{CodexPrivacyReading, read_codex_privacy};
use crate::service::home::personal_home;
use crate::service::registry::personal_folder;
use crate::service::registry::personal_folder::read::{
    FolderReading, PersonalFolderRead, ReadFolderAction, check_guest_personal_folder,
};
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::{CodexError, read_codex_failure_words};

pub(super) struct HomeReplies<Config> {
    pub(super) home: CodexConfigRead<Config>,
    pub(super) projects: Vec<Option<CodexConfigRead<Config>>>,
}

#[derive(Serialize, Deserialize)]
struct Files {
    homes: Vec<CodexRuleAccountHome>,
    projects: Vec<RuleProject>,
    folders: Vec<HomeRuleFolders>,
    place: Option<Place>,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Privacy(PathBuf),
    Folder(ReadFolderAction),
    Mcp(ProjectRequest),
    List(Files),
    Revoke(Files, ProviderStandingRuleId),
    Project {
        home_folder: PathBuf,
        codex_home: PathBuf,
        edit: ProjectEdit,
    },
}

impl CodexPrivacyReading {
    /// Read the person's settings on the system that owns them. A guest launch
    /// needs its selected live channel even if the privacy file itself is absent.
    pub(crate) async fn for_launch(
        services: &CodexServiceDependencies,
        personal: &Path,
    ) -> Result<Self, CodexError> {
        let Some(guest) = &services.guest else {
            return Ok(read_codex_privacy(personal).await);
        };
        RuleFileRequest::send_if_running(
            &services.spawner,
            GuestTarget::Selected(guest),
            DESCRIPTOR.provider_id(),
            &Request::Privacy(personal_folder(guest)),
        )
        .await
        .map_err(CodexError::Driver)?
        .ok_or_else(|| CodexError::Transport {
            detail: "The distribution disconnected before Codex could read its privacy settings."
                .to_owned(),
            cause: None,
        })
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
        project_folders: Vec<PathBuf>,
        rule: ProviderAskRule,
    },
    /// Remove only the requested rule from folders enabled by Codex.
    Revoke {
        rule_folders: Vec<CodexRuleFolder>,
        project_folder: PathBuf,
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
        let request = Request::Project {
            home_folder: guest.user_home.clone(),
            codex_home: PathBuf::from(home.linux_path),
            edit: self,
        };
        RuleFileRequest::send(
            &service.dependencies().spawner,
            guest,
            DESCRIPTOR.provider_id(),
            &request,
        )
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
            let (files, ignored) = self.read_rule_folders(&sources).await?;
            let rows = if let Some(guest) = &sources.guest {
                RuleFileRequest::send(
                    &sources.spawner,
                    guest,
                    DESCRIPTOR.provider_id(),
                    &Request::List(files),
                )
                .await?
            } else {
                files.list().await.map_err(internal)?
            };
            Ok(RuleReading { rows, ignored })
        })
    }

    fn revoke_standing_rule(
        &self,
        sources: RuleSources,
        id: ProviderStandingRuleId,
    ) -> BoxFuture<'_, Result<RuleRevoke, DriverError>> {
        Box::pin(async move {
            let (files, ignored) = self.read_rule_folders(&sources).await?;
            let result = if let Some(guest) = &sources.guest {
                RuleFileRequest::send(
                    &sources.spawner,
                    guest,
                    DESCRIPTOR.provider_id(),
                    &Request::Revoke(files, id),
                )
                .await?
            } else {
                files.revoke(&id).await?
            };
            Ok(RuleRevoke::from_read(result, &ignored))
        })
    }

    fn list_protected_paths(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderProtectedPath>, DriverError>> {
        Box::pin(async move {
            let mut rows = Vec::new();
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
                evaluation_time_limit: RULE_EVALUATION_TIME_LIMIT,
            };
            for account in sources.accounts.iter().map(Some).chain([None]) {
                if let Some((replies, requirements)) = self
                    .read_rule_home::<CodexPermissionConfig>(&sources, account, &mut ignored, true)
                    .await?
                {
                    list_home_rows(&mut rows, &listing, &replies, &requirements)
                        .map_err(internal)?;
                }
            }
            Ok(RuleReading { rows, ignored })
        })
    }
}

impl CodexDriver {
    async fn read_rule_folders(
        &self,
        sources: &RuleSources,
    ) -> Result<(Files, Vec<ProviderIgnoredSettings>), DriverError> {
        let mut ignored = Vec::new();
        let mut homes = Vec::new();
        let mut folders = Vec::new();
        for account in sources.accounts.iter().map(Some).chain([None]) {
            let Some((replies, _)) = self
                .read_rule_home::<IgnoredAny>(sources, account, &mut ignored, false)
                .await?
            else {
                continue;
            };
            homes.push(CodexRuleAccountHome {
                account_id: account.cloned(),
                home_folder: sources.guest.as_ref().map_or_else(
                    || self.project_rules.home_folder.clone(),
                    |guest| guest.user_home.clone(),
                ),
            });
            folders.push(HomeRuleFolders {
                home: codex_rule_folders(&replies.home)?,
                projects: replies
                    .projects
                    .iter()
                    .map(|reply| {
                        reply
                            .as_ref()
                            .map(codex_rule_folders)
                            .transpose()
                            .map(Option::unwrap_or_default)
                    })
                    .collect::<Result<_, CodexError>>()?,
            });
        }
        Ok((
            Files {
                homes,
                projects: sources.projects.clone(),
                folders,
                place: sources.place.clone(),
            },
            ignored,
        ))
    }

    async fn read_rule_home<Config: DeserializeOwned>(
        &self,
        sources: &RuleSources,
        account: Option<&ProviderAccountId>,
        ignored: &mut Vec<ProviderIgnoredSettings>,
        needs_requirements: bool,
    ) -> Result<Option<(HomeReplies<Config>, CodexPermissionRequirements)>, DriverError> {
        let read = |service: Arc<CodexService>| async move {
            let connection = service.connection()?;
            let home = read_codex_config(&connection, None, true).await?;
            let requirements = if needs_requirements {
                read_codex_requirements(&connection)
                    .await?
                    .unwrap_or_default()
            } else {
                CodexPermissionRequirements::default()
            };
            let mut projects = Vec::new();
            for project in &sources.projects {
                let read =
                    read_codex_config(&connection, Some(&project.project_folder), true).await;
                projects.push(read);
            }
            Ok::<_, CodexError>((home, projects, requirements))
        };
        let guest = match &sources.guest {
            Some(distribution) => Some(
                sources
                    .guest_for_account(distribution, &DESCRIPTOR, account)
                    .await?,
            ),
            None => None,
        };
        let result = if let Some(id) = account {
            self.registry
                .read_on_account_home(id, guest.as_ref(), read)
                .await
        } else {
            self.registry
                .read_on_personal_folder(guest.as_ref(), PersonalFolderRead::Config, read)
                .await
        };
        let mut skipped = |error: CodexError| -> Result<(), DriverError> {
            let Some(message) = read_codex_failure_words(&error) else {
                return Err(error.into());
            };
            let row = ProviderIgnoredSettings {
                file: None,
                open_path: None,
                account_id: account.cloned(),
                place: sources.place.clone(),
                message,
            };
            if !ignored.contains(&row) {
                ignored.push(row);
            }
            Ok(())
        };
        let (home, replies, requirements) = match result {
            Ok(reading) => reading,
            Err(error) => {
                skipped(error)?;
                return Ok(None);
            }
        };
        let mut projects = Vec::new();
        for reply in replies {
            match reply {
                Ok(reply) => projects.push(Some(reply)),
                Err(error) => {
                    skipped(error)?;
                    projects.push(None);
                }
            }
        }
        Ok(Some((HomeReplies { home, projects }, requirements)))
    }
}

impl Files {
    fn sources(&self) -> CodexRuleListingSources<'_> {
        CodexRuleListingSources {
            account_homes: &self.homes,
            projects: &self.projects,
            place: self.place.as_ref(),
            path_rules: PathRules::NATIVE,
            evaluation_time_limit: RULE_EVALUATION_TIME_LIMIT,
        }
    }

    async fn list(&self) -> Result<Vec<ProviderStandingRule>, CodexRulesError> {
        list_codex_standing_rules(&self.sources(), &self.folders).await
    }

    async fn revoke(
        &self,
        id: &ProviderStandingRuleId,
    ) -> Result<ProviderStandingRuleRevokeOutcome, RuleRefusal> {
        revoke_listed_rule(&self.sources(), &self.folders, id)
            .await
            .map_err(|error| match error {
                CodexRulesError::RuleInUneditedFile { .. } => RuleRefusal::Uneditable,
                _ => RuleRefusal::Refused(read_provider_words(&error.to_string()).map_or_else(
                    || "Codex could not revoke this rule.".into(),
                    |text| text.as_str().to_owned(),
                )),
            })
    }
}

/// Resolve the personal folder from the distribution's own login environment.
fn guest_personal_home(services: &GuestFileServices) -> io::Result<(PathBuf, bool)> {
    let login = guest_environment(&services.spawner)?.snapshot();
    Ok(personal_home(&login, user_home(&login)?, PathRules::Posix))
}

/// Read personal settings locally or manage the distribution's Codex rule files.
pub fn serve_rule_files(
    services: GuestFileServices,
    input: Value,
) -> BoxFuture<'static, io::Result<Result<Value, RuleRefusal>>> {
    Box::pin(async move {
        match serde_json::from_value(input)? {
            Request::Privacy(selected) => {
                let (personal, _) = guest_personal_home(&services)?;
                check_guest_personal_folder(&selected, &personal)?;
                Ok(Ok(serde_json::to_value(
                    read_codex_privacy(&personal).await,
                )?))
            }
            Request::Mcp(request) => {
                let folders = guest_folders(&services.spawner)?;
                let (personal, _) = guest_personal_home(&services)?;
                let reply = request.on_disk(&folders.data, Some(&personal)).await;
                Ok(Ok(serde_json::to_value(reply)?))
            }
            Request::Folder(action) => {
                let folders = guest_folders(&services.spawner)?;
                let personal = guest_personal_home(&services)?;
                let selected = action.on_disk(&folders.data, Some(personal)).await?;
                Ok(Ok(serde_json::to_value(selected)?))
            }
            Request::Project {
                home_folder,
                codex_home,
                edit,
            } => {
                let port = Arc::new(PortRegistration::new("repository reader"));
                port.register(services.repositories)
                    .map_err(io::Error::other)?;
                let files = CodexProjectRuleFiles {
                    home_folder,
                    repositories: port,
                };
                match edit {
                    ProjectEdit::Grant {
                        project_folders,
                        rule,
                    } => {
                        let rules: Arc<dyn CodexProjectRules> = Arc::new(files);
                        save_project_rule(&rules, &codex_home, &project_folders, &rule)
                            .await
                            .map_err(io::Error::other)?;
                    }
                    ProjectEdit::Revoke {
                        rule_folders,
                        project_folder,
                        rule,
                    } => {
                        files
                            .revoke(&rule_folders, &codex_home, &project_folder, &rule)
                            .await
                            .map_err(io::Error::other)?;
                    }
                }
                Ok(Ok(Value::Null))
            }
            Request::List(files) => Ok(Ok(serde_json::to_value(
                files.list().await.map_err(io::Error::other)?,
            )?)),
            Request::Revoke(files, id) => match files.revoke(&id).await {
                Ok(outcome) => Ok(Ok(serde_json::to_value(outcome)?)),
                Err(refusal) => Ok(Err(refusal)),
            },
        }
    })
}

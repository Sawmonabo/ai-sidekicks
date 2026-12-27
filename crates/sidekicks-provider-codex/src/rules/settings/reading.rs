//! Read a place's settings through each home's own Codex, under one selected login.

use std::path::Path;
use std::sync::Arc;

use serde::de::{DeserializeOwned, IgnoredAny};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::rules::ProviderIgnoredSettings;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::contract::rules::RuleSources;

use super::{Files, HomeReplies, RuleHome, changed_settings};
use crate::DESCRIPTOR;
use crate::config_read::permission_profiles::CodexPermissionRequirements;
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigRead, read_codex_config, read_codex_requirements,
};
use crate::plugins::accounts::files::FileHomes;
use crate::rules::listing::{CodexRuleAccountHome, HomeRuleFolders};
use crate::rules::loading::codex_rule_folders;
use crate::rules::login::RuleLogin;
use crate::service::registry::personal_folder::read::{PersonalFolder, PersonalFolderRead};
use crate::service::registry::{CodexServiceRegistry, personal_folder};
use crate::service::supervisor::CodexService;
use crate::session::errors::{CodexError, read_codex_failure_words};

type Contribution<'a, T> = (Option<&'a ProviderAccountId>, RuleLogin, T);

pub(super) struct HomeReads<'a> {
    registry: &'a CodexServiceRegistry,
    sources: &'a RuleSources,
    personal: PersonalFolder,
}

impl<'a> HomeReads<'a> {
    pub(super) async fn new(
        registry: &'a CodexServiceRegistry,
        sources: &'a RuleSources,
    ) -> Result<Self, CodexError> {
        let personal = registry
            .select_personal_folder(sources.guest.as_ref())
            .await?;
        Ok(Self {
            registry,
            sources,
            personal,
        })
    }

    pub(super) async fn read<Config: DeserializeOwned>(
        &self,
        account: Option<&ProviderAccountId>,
        ignored: &mut Vec<ProviderIgnoredSettings>,
        needs_requirements: bool,
    ) -> Option<RuleHome<Config>> {
        let result = self.read_one(account, ignored, needs_requirements).await;
        match result {
            Ok(reading) => Some(reading),
            Err(error) => {
                self.skipped(ignored, account, &error);
                None
            }
        }
    }

    async fn read_one<Config: DeserializeOwned>(
        &self,
        account: Option<&ProviderAccountId>,
        ignored: &mut Vec<ProviderIgnoredSettings>,
        needs_requirements: bool,
    ) -> Result<RuleHome<Config>, CodexError> {
        let sources = self.sources;
        let read = |service: Arc<CodexService>| async move {
            let connection = service.connection()?;
            let (mut login, _payer) = RuleLogin::begin_read(&service, &connection)?;
            if login.selected.as_os_str() != self.personal.source().as_os_str()
                || service.provider_account_id().as_ref() != account
            {
                return Err(changed_settings());
            }

            let home = read_codex_config(&connection, None, true).await?;
            if account.is_none() {
                self.check_personal_layer(&home)?;
            }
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
                match read {
                    Ok(reply) => {
                        if account.is_none() {
                            self.check_personal_layer(&reply)?;
                        }
                        projects.push(Some(reply));
                    }
                    Err(error) => {
                        self.skipped(ignored, account, &error);
                        projects.push(None);
                    }
                }
            }
            let selected = FileHomes::selected(&service);
            login.confirm_read(&service, &connection)?;
            login.for_listing(&service, &self.personal);
            Ok::<_, CodexError>(RuleHome {
                replies: HomeReplies { home, projects },
                requirements,
                selected,
                login,
            })
        };
        let guest = match &sources.guest {
            Some(distribution) => Some(
                sources
                    .guest_for_account(distribution, &DESCRIPTOR, account)
                    .await
                    .map_err(CodexError::Driver)?,
            ),
            None => None,
        };
        let selected = guest
            .as_deref()
            .map_or_else(|| self.registry.personal_home(), personal_folder);
        if selected.as_os_str() != self.personal.source().as_os_str() {
            return Err(changed_settings());
        }
        if let Some(id) = account {
            self.registry
                .read_on_account_home(id, guest.as_ref(), read)
                .await
        } else {
            let held = self
                .registry
                .hold_selected_personal_service(
                    guest.as_ref(),
                    PersonalFolderRead::Config,
                    &self.personal,
                )
                .await?;
            read(Arc::clone(held.service())).await
        }
    }

    // Codex resolves CODEX_HOME at startup. A terminal still serving the previous
    // target of a link must not authorize reads or edits on either target.
    fn check_personal_layer<Config>(
        &self,
        read: &CodexConfigRead<Config>,
    ) -> Result<(), CodexError> {
        let Some((root, _)) = self.personal.original() else {
            return Ok(());
        };
        for source in read
            .layers
            .iter()
            .flatten()
            .map(|layer| &layer.name)
            .chain(read.origins.values().map(|origin| &origin.name))
            .filter(|source| source.kind == CodexConfigLayerSource::USER_KIND)
        {
            if source
                .file
                .as_deref()
                .and_then(|file| Path::new(file).parent())
                != Some(root)
            {
                return Err(changed_settings());
            }
        }
        Ok(())
    }

    // Authorize each contribution before deduplication. An account replaced
    // while a later one was being read cannot hide that later home's rows.
    pub(super) async fn accept<T>(
        &self,
        pending: &mut Vec<Contribution<'a, T>>,
        ignored: &mut Vec<ProviderIgnoredSettings>,
    ) -> Result<(), CodexError> {
        let now = self
            .registry
            .select_personal_folder(self.sources.guest.as_ref())
            .await?;
        if now.source().as_os_str() != self.personal.source().as_os_str()
            || now.original() != self.personal.original()
        {
            return Err(changed_settings());
        }
        self.retain_current(pending, ignored);
        Ok(())
    }

    fn retain_current<T>(
        &self,
        pending: &mut Vec<Contribution<'a, T>>,
        ignored: &mut Vec<ProviderIgnoredSettings>,
    ) {
        pending.retain(|(account, login, _)| match login.check_account() {
            Ok(()) => true,
            Err(error) => {
                self.skipped(ignored, *account, &error);
                false
            }
        });
    }

    fn skipped(
        &self,
        ignored: &mut Vec<ProviderIgnoredSettings>,
        account: Option<&ProviderAccountId>,
        error: &CodexError,
    ) {
        let message = read_codex_failure_words(error)
            .or_else(|| read_provider_words("Codex settings could not be read here."))
            .expect("the settings notice fits the provider message limit");
        let row = ProviderIgnoredSettings {
            file: None,
            open_path: None,
            account_id: account.cloned(),
            place: self.sources.place.clone(),
            message,
        };
        if !ignored.contains(&row) {
            ignored.push(row);
        }
    }
}

/// Keep the authorizing logins on the host until the combined file read or edit settles.
pub(super) struct StandingRead<'a> {
    reads: HomeReads<'a>,
    pending: Vec<Contribution<'a, HomeRuleFolders>>,
    personal_read: bool,
    pub(super) ignored: Vec<ProviderIgnoredSettings>,
}

impl<'a> StandingRead<'a> {
    pub(super) async fn new(
        registry: &'a CodexServiceRegistry,
        sources: &'a RuleSources,
    ) -> Result<Self, CodexError> {
        let mut read = Self {
            reads: HomeReads::new(registry, sources).await?,
            pending: Vec::new(),
            personal_read: false,
            ignored: Vec::new(),
        };
        for account in &sources.accounts {
            read.add(Some(account)).await?;
        }
        Ok(read)
    }

    async fn add(&mut self, account: Option<&'a ProviderAccountId>) -> Result<(), CodexError> {
        if let Some(read) = self
            .reads
            .read::<IgnoredAny>(account, &mut self.ignored, false)
            .await
        {
            let folders = read.folders()?;
            self.pending.push((account, read.login, folders));
        }
        Ok(())
    }

    pub(super) fn logins(&self) -> impl Iterator<Item = &RuleLogin> {
        self.pending.iter().map(|(_, login, _)| login)
    }

    pub(super) fn lost_account(&mut self) -> bool {
        let before = self.pending.len();
        self.reads
            .retain_current(&mut self.pending, &mut self.ignored);
        self.pending.len() != before
    }

    fn needs_personal(&self) -> bool {
        !self.personal_read
            && !self
                .pending
                .iter()
                .any(|(_, _, folders)| folders.home.iter().any(|layer| layer.personal.is_some()))
    }

    pub(super) async fn files(&mut self, native_home: &Path) -> Result<Files, CodexError> {
        // A managed layer may stand in for the personal home only if its
        // account survives the final folder check. Read the fallback at most once.
        loop {
            if self.needs_personal() {
                self.personal_read = true;
                self.add(None).await?;
            }
            self.reads
                .accept(&mut self.pending, &mut self.ignored)
                .await?;
            if !self.needs_personal() {
                break;
            }
        }
        let sources = self.reads.sources;
        let home = sources
            .guest
            .as_ref()
            .map_or(native_home, |guest| guest.user_home.as_path());
        let (homes, folders) = self
            .pending
            .iter()
            .map(|(account, _, folders)| {
                let home = CodexRuleAccountHome {
                    account_id: account.cloned(),
                    home_folder: home.to_owned(),
                };
                (home, folders.clone())
            })
            .unzip();
        Ok(Files {
            command: sources
                .guest
                .as_ref()
                .and_then(|guest| guest.command.clone()),
            homes,
            projects: sources.projects.clone(),
            folders,
            place: sources.place.clone(),
        })
    }
}

impl RuleHome<IgnoredAny> {
    fn folders(&self) -> Result<HomeRuleFolders, CodexError> {
        let folders = |reply: &CodexConfigRead<IgnoredAny>| {
            codex_rule_folders(reply, self.selected.as_ref(), &self.login)
        };
        Ok(HomeRuleFolders {
            home: folders(&self.replies.home)?,
            projects: self
                .replies
                .projects
                .iter()
                .map(|reply| {
                    reply
                        .as_ref()
                        .map(folders)
                        .transpose()
                        .map(Option::unwrap_or_default)
                })
                .collect::<Result<_, CodexError>>()?,
        })
    }
}

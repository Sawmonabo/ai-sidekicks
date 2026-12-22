//! Provider files are read anew for each call, scoped to registered homes and attached projects.
//! A client can request a revoke by the digest of a rule, never by path or text.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::rules::{
    ProviderProtectedPath, ProviderProtectedPathListResponse, ProviderStandingRuleListResponse,
    ProviderStandingRuleRevokeOutcome, ProviderStandingRuleRevokeRequest,
    ProviderStandingRuleRevokeResponse,
};
use sidekicks_contracts::provider::settings::{
    ProviderInstallation, ProviderProtectedPathList, ProviderRequest, ProviderStandingRuleList,
    ProviderStandingRuleRevoke,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_platforms::Spawner;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::driver::contract::rules::{RuleProject, RuleSources};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::run::posture::{CURATED_CREDENTIAL_POLICY_REF, ExecutionPostureService};
use sidekicks_provider::wsl::prepare_home;
use sidekicks_workspace::project::records::ProjectRecords;

use super::installation::Installations;

/// The machine's existing provider, account, project and protection services.
pub(crate) struct RuleMethods {
    /// The providers that serve these calls.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Resolves each account and the distributions where it has a home.
    pub(crate) accounts: Arc<ProviderAccountRegistry>,
    /// Lists only roots which remain attached.
    pub(crate) projects: Arc<ProjectRecords>,
    /// The credential policy shared with actual runs.
    pub(crate) postures: Arc<ExecutionPostureService>,
    /// The providers' commands in each place.
    pub(crate) installations: Arc<Installations>,
    /// Opens the guest channel.
    pub(crate) spawner: Spawner,
}

/// Registers both lists and the single-rule revoke. A duplicate method fails registration.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    methods: RuleMethods,
) -> Result<(), RegistrationError> {
    let methods = Arc::new(methods);
    let listing = Arc::clone(&methods);
    registry.register::<ProviderStandingRuleList, _>(
        move |request: ProviderRequest, _: HandlerContext| {
            let methods = Arc::clone(&listing);
            async move { methods.list(request.provider).await }.boxed()
        },
    )?;
    let paths = Arc::clone(&methods);
    registry.register::<ProviderProtectedPathList, _>(
        move |request: ProviderRequest, _: HandlerContext| {
            let methods = Arc::clone(&paths);
            async move { methods.paths(request.provider).await }.boxed()
        },
    )?;
    registry.register::<ProviderStandingRuleRevoke, _>(
        move |request: ProviderStandingRuleRevokeRequest, _: HandlerContext| {
            let methods = Arc::clone(&methods);
            async move { methods.revoke(request).await }.boxed()
        },
    )
}

impl RuleMethods {
    async fn sources(&self, provider: &ProviderId) -> Result<Vec<RuleSources>, HandlerError> {
        let descriptor = self.providers.descriptor(provider)?;
        let settings = self.installations.settings.read().await?;
        let places = self
            .installations
            .readings(provider, &settings.settings.provider_command_paths)
            .await?;
        let stopped = self.installations.stopped();
        let accounts = self.accounts.list(Some(provider.clone())).await?;
        let projects = self.projects.read_attached_roots().await?;
        let mut sources = Vec::new();
        for reading in places {
            if !matches!(
                reading.installation,
                Some(ProviderInstallation::Installed { .. })
            ) {
                continue;
            }
            let guest = if let Some(Place::Wsl(place)) = &reading.place {
                if stopped
                    .as_ref()
                    .is_some_and(|list| list.as_slice().contains(place))
                {
                    continue;
                }
                let mut guest = prepare_home(&self.spawner, place, descriptor, None)
                    .await
                    .map_err(internal)?;
                guest.command = reading.command_path.map(|path| path.as_str().to_owned());
                Some(Arc::new(guest))
            } else {
                None
            };
            sources.push(RuleSources {
                registry: Arc::clone(&self.accounts),
                accounts: accounts
                    .iter()
                    .filter(|account| {
                        guest
                            .as_ref()
                            .is_none_or(|home| account.distribution_homes.contains(&home.place))
                    })
                    .map(|account| account.account_id.clone())
                    .collect(),
                projects: projects
                    .iter()
                    .filter(|root| match &root.place {
                        Some(Place::Wsl(_)) => root.place == reading.place,
                        Some(Place::Windows(_)) | None => guest.is_none(),
                    })
                    .map(|root| RuleProject {
                        repo_mount_id: root.repo_mount_id,
                        project_folder: root.canonical_root.clone(),
                    })
                    .collect(),
                place: reading.place,
                guest,
                spawner: self.spawner.clone(),
            });
        }
        Ok(sources)
    }

    async fn list(
        &self,
        provider: ProviderId,
    ) -> Result<ProviderStandingRuleListResponse, HandlerError> {
        let driver = self.providers.lookup(&provider)?;
        let mut rules = Vec::new();
        let mut ignored = Vec::new();
        for source in self.sources(&provider).await? {
            let reading = driver.list_standing_rules(source).await?;
            rules.extend(reading.rows);
            ignored.extend(reading.ignored);
        }
        Ok(ProviderStandingRuleListResponse {
            provider,
            rules,
            ignored,
            effect: driver.rule_effect(),
        })
    }

    async fn revoke(
        &self,
        request: ProviderStandingRuleRevokeRequest,
    ) -> Result<ProviderStandingRuleRevokeResponse, HandlerError> {
        let driver = self.providers.lookup(&request.provider)?;
        let mut outcome = ProviderStandingRuleRevokeOutcome::AlreadyAbsent;
        for source in self.sources(&request.provider).await? {
            outcome = driver
                .revoke_standing_rule(source, request.rule_id.clone())
                .await?;
            if outcome == ProviderStandingRuleRevokeOutcome::Revoked {
                break;
            }
        }
        Ok(ProviderStandingRuleRevokeResponse {
            rule_id: request.rule_id,
            outcome,
        })
    }

    async fn paths(
        &self,
        provider: ProviderId,
    ) -> Result<ProviderProtectedPathListResponse, HandlerError> {
        let driver = self.providers.lookup(&provider)?;
        let mut entries = Vec::new();
        let mut denies = Vec::new();
        let mut ignored = Vec::new();
        for source in self.sources(&provider).await? {
            let native;
            let built_in = if let Some(guest) = &source.guest {
                &guest.deny_paths
            } else {
                native = self
                    .postures
                    .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
                    .await
                    .map_err(internal)?;
                &native.deny_paths
            };
            for path in built_in {
                entries.push(ProviderProtectedPath::BuiltIn {
                    place: source.place.clone(),
                    pattern: FreeFormText::new(path.path.to_string_lossy().into_owned())
                        .map_err(internal)?,
                });
            }
            let reading = driver.list_protected_paths(source).await?;
            denies.extend(reading.rows);
            ignored.extend(reading.ignored);
        }
        entries.extend(denies);
        let enforcement = sidekicks_contracts::wire::text::FreeFormText::new(
            driver.path_enforcement().to_owned(),
        )
        .map_err(internal)?;
        Ok(ProviderProtectedPathListResponse {
            provider,
            entries,
            ignored,
            enforcement,
        })
    }
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}

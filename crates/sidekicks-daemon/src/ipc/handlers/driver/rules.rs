//! Provider files are read anew for each call, scoped to registered homes and attached projects.
//! A client can request a revoke by the digest of a rule, never by path or text.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::rules::{
    ProviderIgnoredSettings, ProviderProtectedPath, ProviderProtectedPathListResponse,
    ProviderStandingRuleListResponse, ProviderStandingRuleRevokeOutcome,
    ProviderStandingRuleRevokeRequest, ProviderStandingRuleRevokeResponse,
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
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::rules::{
    RuleProject, RuleRefusal, RuleRevoke, RuleSources,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::run::posture::{CURATED_CREDENTIAL_POLICY_REF, ExecutionPostureService};
use sidekicks_provider::wsl::{GuestTarget, prepare_home};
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

struct RuleInventory {
    sources: Vec<RuleSources>,
    unavailable: Vec<ProviderIgnoredSettings>,
    // The rule id alone cannot identify a place whose files were unavailable.
    skipped: bool,
}

fn unavailable(place: Option<Place>) -> ProviderIgnoredSettings {
    ProviderIgnoredSettings {
        place,
        file: None,
        open_path: None,
        account_id: None,
        message: FreeFormText::new("Settings could not be read here.".to_owned())
            .expect("the notice fits a provider failure"),
    }
}

impl RuleMethods {
    async fn inventory(&self, provider: &ProviderId) -> Result<RuleInventory, HandlerError> {
        let descriptor = self.providers.descriptor(provider)?;
        let settings = self.installations.settings.read().await?;
        let readings = self
            .installations
            .readings(provider, &settings.settings.provider_command_paths)
            .await?;
        let mut skipped = !readings.missing_distributions.is_empty();
        let mut notices = readings
            .missing_distributions
            .into_iter()
            .filter(|row| matches!(row.installation, ProviderInstallation::Installed { .. }))
            .map(|row| unavailable(row.place))
            .collect::<Vec<_>>();
        let accounts = self.accounts.list(Some(provider.clone())).await?;
        let projects = self.projects.read_attached_roots().await?;
        let has_native_files = !accounts.is_empty()
            || projects
                .iter()
                .any(|root| !matches!(root.place, Some(Place::Wsl(_))));
        let mut sources = Vec::new();
        for reading in readings.places {
            match reading.installation {
                Some(ProviderInstallation::Installed { .. }) => {}
                Some(
                    ProviderInstallation::NoBuildForSystem {}
                    | ProviderInstallation::DistributionNeedsWsl2 {},
                ) => continue,
                Some(ProviderInstallation::Indeterminate {}) => {
                    notices.push(unavailable(reading.place));
                    skipped = true;
                    continue;
                }
                Some(ProviderInstallation::NotInstalled {}) | None => {
                    if has_native_files && !matches!(reading.place, Some(Place::Wsl(_))) {
                        notices.push(unavailable(reading.place));
                    }
                    skipped = true;
                    continue;
                }
            }
            let guest = if let Some(Place::Wsl(place)) = &reading.place {
                let target = GuestTarget::Running(place);
                let mut guest = match prepare_home(&self.spawner, target, descriptor, None).await {
                    Ok(guest) => guest,
                    Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                        notices.push(unavailable(reading.place));
                        skipped = true;
                        continue;
                    }
                    Err(error) => return Err(internal(error)),
                };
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
        let mut reported = sources
            .iter()
            .map(|source| source.place.clone())
            .chain(notices.iter().map(|notice| notice.place.clone()))
            .collect::<HashSet<_>>();
        let guests = accounts
            .iter()
            .flat_map(|account| account.distribution_homes.places())
            .chain(projects.iter().filter_map(|root| match &root.place {
                Some(Place::Wsl(place)) => Some(place),
                Some(Place::Windows(_)) | None => None,
            }));
        for guest in guests {
            let place = Some(Place::Wsl(guest.clone()));
            if reported.insert(place.clone()) {
                notices.push(unavailable(place));
                skipped = true;
            }
        }
        Ok(RuleInventory {
            sources,
            unavailable: notices,
            skipped,
        })
    }

    async fn list(
        &self,
        provider: ProviderId,
    ) -> Result<ProviderStandingRuleListResponse, HandlerError> {
        let driver = self.providers.lookup(&provider)?;
        let mut rules = Vec::new();
        let inventory = self.inventory(&provider).await?;
        let mut ignored = inventory.unavailable;
        for source in inventory.sources {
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
        let inventory = self.inventory(&request.provider).await?;
        let mut incomplete = inventory.skipped || inventory.sources.is_empty();
        for source in inventory.sources {
            match driver
                .revoke_standing_rule(source, request.rule_id.clone())
                .await?
            {
                RuleRevoke::Incomplete => incomplete = true,
                RuleRevoke::Confirmed(ProviderStandingRuleRevokeOutcome::AlreadyAbsent) => {}
                RuleRevoke::Confirmed(ProviderStandingRuleRevokeOutcome::Revoked) => {
                    outcome = ProviderStandingRuleRevokeOutcome::Revoked;
                    break;
                }
            }
        }
        if outcome == ProviderStandingRuleRevokeOutcome::AlreadyAbsent && incomplete {
            return Err(DriverError::from(RuleRefusal::Refused(
                "Some settings are unavailable, so the rule could not be checked.".into(),
            ))
            .into());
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
        let inventory = self.inventory(&provider).await?;
        let mut ignored = inventory.unavailable;
        for source in inventory.sources {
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

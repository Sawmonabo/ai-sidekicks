//! The settings a provider reads in one place. The daemon supplies the attached projects and
//! registered homes for each call. Only a driver's file operations run on a guest's filesystem.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::rules::{
    ProviderIgnoredSettings, ProviderProtectedPath, ProviderRuleEffect, ProviderStandingRule,
    ProviderStandingRuleId, ProviderStandingRuleRevokeOutcome,
};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, Operation};

use super::error::DriverError;
use crate::port::permission_ask::{ProviderRuleNotKeptError, RuleGrantRejection};
use crate::wsl::{GuestHome, GuestScope, GuestTarget};

/// An attached project in the place where the provider reads its settings.
#[derive(Clone, Serialize, Deserialize)]
pub struct RuleProject {
    /// Its active mount.
    pub repo_mount_id: RepoMountId,
    /// Its root in the provider's path spelling.
    pub project_folder: PathBuf,
}

/// Every project and account home the provider can read in one place.
pub struct RuleSources {
    /// Resolves registered account folders in this place.
    pub registry: Arc<crate::account::registry::ProviderAccountRegistry>,
    /// The accounts that have a home here.
    pub accounts: Vec<ProviderAccountId>,
    /// The active projects here.
    pub projects: Vec<RuleProject>,
    /// The origin of every rule, absent on a single-place machine.
    pub place: Option<Place>,
    /// The distribution's paths and login environment for an off-host read.
    pub guest: Option<Arc<GuestHome>>,
    /// The shared channel to the distribution.
    pub spawner: Spawner,
}

/// Rows from the provider and the files the provider skipped.
#[derive(Serialize, Deserialize)]
pub struct RuleReading<Row> {
    /// The entries in force, ordered as the provider returned them.
    pub rows: Vec<Row>,
    /// The provider's explanations for ignored settings.
    pub ignored: Vec<ProviderIgnoredSettings>,
}

/// The settings page's reads and its one edit. No read takes a path supplied by the client.
pub trait ProviderRules {
    /// When the provider follows a change to a rule.
    fn rule_effect(&self) -> ProviderRuleEffect;

    /// How this provider enforces blocked paths at different permission levels.
    fn path_enforcement(&self) -> &'static str;

    /// Reads the provider's active rules, failing when the provider cannot be reached.
    fn list_standing_rules(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderStandingRule>, DriverError>>;

    /// Rechecks the id before editing. Refuses read-only rules and unsafe edits.
    fn revoke_standing_rule(
        &self,
        sources: RuleSources,
        id: ProviderStandingRuleId,
    ) -> BoxFuture<'_, Result<RuleRevoke, DriverError>>;

    /// Reads the provider's own denies, failing when the provider cannot be reached.
    fn list_protected_paths(
        &self,
        sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderProtectedPath>, DriverError>>;
}

/// The result of checking one place for a rule. Edit failures remain driver errors.
pub enum RuleRevoke {
    /// The provider removed the rule or confirmed its absence.
    Confirmed(ProviderStandingRuleRevokeOutcome),
    /// No match was found among the readable files, but at least one file was skipped.
    Incomplete,
}

impl RuleRevoke {
    /// A missed id proves absence only when the provider could inspect every source.
    pub fn from_read(
        outcome: ProviderStandingRuleRevokeOutcome,
        ignored: &[ProviderIgnoredSettings],
    ) -> Self {
        if outcome == ProviderStandingRuleRevokeOutcome::AlreadyAbsent && !ignored.is_empty() {
            Self::Incomplete
        } else {
            Self::Confirmed(outcome)
        }
    }
}

/// A driver's file operation, dispatched to the same driver in the distribution.
#[derive(Serialize, Deserialize)]
pub struct RuleFileRequest {
    provider: ProviderId,
    scope: GuestScope,
    input: Value,
}

impl Operation for RuleFileRequest {
    const SERVICE: &'static str = "rule-files";
}

/// A refusal the guest and native drivers report in the same way.
#[derive(Debug, Serialize, Deserialize)]
pub enum RuleRefusal {
    /// The provider owns this rule and allows no edit.
    Uneditable,
    /// Changing the file would leave an invalid or ineffective edit.
    Refused(String),
    /// The provider named the problem with a proposed edit.
    EditRejected(String),
    /// The call was answered but the provider rejected the new grant.
    GrantRejected(RuleGrantRejection),
}

impl From<RuleRefusal> for DriverError {
    fn from(error: RuleRefusal) -> Self {
        match error {
            RuleRefusal::Uneditable => DomainError::new(
                "This rule is managed and cannot be revoked.",
                RefusalCode::ProviderStandingRuleUneditable,
            ),
            RuleRefusal::GrantRejected(refusal) => {
                return Self::RuleNotKept(ProviderRuleNotKeptError::Rejected(refusal));
            }
            RuleRefusal::EditRejected(detail) => DomainError::new(
                "The provider rejected the edited rule file.",
                RefusalCode::ProviderStandingRuleRevokeRefused,
            )
            .with_detail(serde_json::json!({ "providerFailureDetail": detail })),
            RuleRefusal::Refused(message) => {
                DomainError::new(message, RefusalCode::ProviderStandingRuleRevokeRefused)
            }
        }
        .into()
    }
}

/// The services available to a driver reading files in a distribution. The database stays
/// on the host. The guest installs bun only when a driver asks to use it.
pub struct GuestFileServices {
    /// The distribution's own repository resolver.
    pub repositories: Arc<dyn crate::port::repository_reader::RepositoryReader>,
    /// Starts the provider's local helpers.
    pub spawner: Spawner,
    /// Shared with workflow steps in this distribution.
    pub bun: Arc<dyn crate::port::bun_program::BunProgram>,
}

/// A driver's file operation over the guest's filesystem.
pub type RuleFileHandler =
    fn(GuestFileServices, Value) -> BoxFuture<'static, io::Result<Result<Value, RuleRefusal>>>;

impl RuleSources {
    /// Resolves the account's existing distribution home with the same command override.
    /// Fails if the guest cannot prepare the home.
    pub async fn guest_for_account(
        &self,
        guest: &GuestHome,
        descriptor: &crate::driver::ProviderDescriptor,
        account: Option<&ProviderAccountId>,
    ) -> Result<Arc<GuestHome>, DriverError> {
        let mut home = crate::wsl::prepare_home(
            &self.spawner,
            GuestTarget::Selected(guest),
            descriptor,
            account.map(|id| (self.registry.as_ref(), id)),
        )
        .await
        .map_err(internal)?;
        home.command.clone_from(&guest.command);
        Ok(Arc::new(home))
    }
}

impl RuleFileRequest {
    /// Refuse a new server with different roots before dispatching or preparing its helpers.
    /// Fails if the selected guest's data folder or host mount changed.
    pub async fn into_checked(self, spawner: &Spawner) -> io::Result<(ProviderId, Value)> {
        // Server-wide cleanup uses only an account id. It must still release its watches
        // when the private mount has gone away.
        if let GuestScope::Selected(roots) = self.scope {
            roots.checked(spawner).await?;
        }
        Ok((self.provider, self.input))
    }

    fn new(
        scope: GuestScope,
        provider: ProviderId,
        input: &impl Serialize,
    ) -> Result<Self, DriverError> {
        Ok(Self {
            scope,
            provider,
            input: serde_json::to_value(input).map_err(internal)?,
        })
    }

    /// Performs an operation only while the distribution is serving. A disconnected server
    /// returns no answer and stays asleep. Use a selected target for all file operations.
    /// A place alone permits only releasing server state by id.
    pub async fn send_if_running<T: serde::de::DeserializeOwned>(
        spawner: &Spawner,
        target: GuestTarget<'_>,
        provider: ProviderId,
        input: &impl Serialize,
    ) -> Result<Option<T>, DriverError> {
        let place = target.place();
        let scope = target.scope();
        let request = Self::new(scope, provider, input)?;
        let reply: Option<Result<Value, RuleRefusal>> =
            wsl::request_if_running(spawner, place, &request)
                .await
                .map_err(internal)?;
        reply
            .transpose()?
            .map(serde_json::from_value)
            .transpose()
            .map_err(internal)
    }

    /// Runs the driver's file operation in the distribution and decodes its result.
    /// Returns the guest's refusal or a transport error if it could not answer.
    pub async fn send<T: serde::de::DeserializeOwned>(
        spawner: &Spawner,
        guest: &GuestHome,
        provider: ProviderId,
        input: &impl Serialize,
    ) -> Result<T, DriverError> {
        let target = GuestTarget::Selected(guest);
        let request = Self::new(target.scope(), provider, input)?;
        let reply: Result<Value, RuleRefusal> =
            target.request(spawner, &request).await.map_err(internal)?;
        serde_json::from_value(reply?).map_err(internal)
    }
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}

#[cfg(any(test, feature = "test-support"))]
impl ProviderRules for super::MockProviderDriver {
    fn path_enforcement(&self) -> &'static str {
        "The test provider protects every path."
    }

    fn rule_effect(&self) -> ProviderRuleEffect {
        ProviderRuleEffect::NextToolCall
    }

    fn list_standing_rules(
        &self,
        _sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderStandingRule>, DriverError>> {
        Box::pin(async {
            Ok(RuleReading {
                rows: Vec::new(),
                ignored: Vec::new(),
            })
        })
    }

    fn revoke_standing_rule(
        &self,
        _sources: RuleSources,
        _id: ProviderStandingRuleId,
    ) -> BoxFuture<'_, Result<RuleRevoke, DriverError>> {
        Box::pin(async {
            Ok(RuleRevoke::Confirmed(
                ProviderStandingRuleRevokeOutcome::AlreadyAbsent,
            ))
        })
    }

    fn list_protected_paths(
        &self,
        _sources: RuleSources,
    ) -> BoxFuture<'_, Result<RuleReading<ProviderProtectedPath>, DriverError>> {
        Box::pin(async {
            Ok(RuleReading {
                rows: Vec::new(),
                ignored: Vec::new(),
            })
        })
    }
}

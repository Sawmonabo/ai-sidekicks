//! The Codex driver's account legs: Codex's own acts on one account's home, each sent on the
//! service that home's own Codex runs, or on the transient service on that home, which every act
//! and read there shares while any holds it; the status read of a pasted API key, on a service of
//! its own apart from every home; and where its memory import reads and lands.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use futures::FutureExt;
use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAccountUsageWindow, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::ProviderSignInArm;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::account::home_lock::AccountHomeLock;
use sidekicks_provider::account::registry::ProviderAccountRegistry;
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::driver::contract::account::usage_actions::ProviderUsageActionLegs;
use sidekicks_provider::driver::contract::account::{
    MemoryImportStore, ObservedAccountIdentity, ProviderAccountLegs, ProviderMemoryImportLegs,
    ProviderObservation, ProviderObserveLegs, ProviderSignInHandle, ProviderSignInLegs,
    ProviderSignInObservation, ProviderSignInStart, ProviderSignOutProgress, ProviderSwitchLegs,
    ProviderTokenLimitsLegs, ProviderTokenStatusLegs, ProviderWindowTurnLegs, QuotaPeriod,
    SessionMoveReport, SessionToMove, SwitchMovesAccepted,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::usage_sink::QuotaFiling;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use crate::DESCRIPTOR;
use crate::account::sign_in::FinishedSignInReads;
use crate::account::token_refresh::{CodexRenewalFlights, CodexTokenRenewer};
use crate::rate_limits::CodexRateLimitFiling;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexServiceDependencies;

pub(crate) mod api_key;
pub(crate) mod auth_file;
mod cloud;
pub(super) mod helper_mode;
mod limits;
pub(crate) mod login;
pub(crate) mod memory;
mod sign_in;
mod sign_out;
pub(crate) mod switch;
pub(crate) mod token_refresh;
mod token_status;
mod usage_actions;
mod window_start;

/// The switch every Codex process of an account home carries, which keeps its sign-in in the
/// home's own `auth.json`.
pub(crate) const CODEX_FILE_CREDENTIAL_STORE: &str = "cli_auth_credentials_store=\"file\"";

/// The switch that keeps a service's sign-in in its process's memory alone, so it writes no
/// `auth.json`: the switching service's, which runs on tokens the daemon hands it, and an API-key
/// home's and a pasted key's status read's, which run on the key they are handed.
pub(crate) const CODEX_EPHEMERAL_CREDENTIAL_STORE: &str =
    "cli_auth_credentials_store=\"ephemeral\"";

/// What Codex's account legs reach a home's Codex through: the driver's services, one per home,
/// the driver's filing of rate limits, the account registry, the binding store a switch moves
/// bindings in, each account's last finished sign-in's status read, each account's dead renewals
/// in a row, and the renewals the switching service's token refresh runs in account homes.
pub(crate) struct CodexAccountLegs {
    registry: Arc<CodexServiceRegistry>,
    dependencies: Arc<CodexServiceDependencies>,
    rate_limits: CodexRateLimitFiling,
    accounts: Arc<PortRegistration<Arc<ProviderAccountRegistry>>>,
    // The binding store, which a switch moves each session's binding in.
    bindings: Arc<dyn RuntimeBindingWriter>,
    // The status read each account's last finished sign-in took on its own connection, until the
    // broker observes it; shared with each running sign-in's task.
    finished_sign_ins: Arc<FinishedSignInReads>,
    // Consecutive dead renewals for each account's current credential generation.
    dead_renewals: Mutex<HashMap<ProviderAccountId, (CredentialGeneration, u8)>>,
    // The daemon's lock on account homes, which each renewal holds.
    account_home_lock: Arc<PortRegistration<Arc<AccountHomeLock>>>,
    // The renewals in flight, one per account, made at the first once the lock is registered.
    token_renewals: OnceLock<CodexRenewalFlights>,
}

impl CodexAccountLegs {
    /// The legs over `registry`, whose services share `dependencies`; limits read are filed
    /// through `rate_limits`, the driver's own filing, each account's mode and reset credits read
    /// and kept in the registry `accounts` registers, a switch's bindings moved in `bindings`, and
    /// each renewal held under the lock `account_home_lock` registers. The switching service's
    /// token refresh is answered through these legs, which hold no strong reference to it.
    pub(crate) fn new(
        registry: Arc<CodexServiceRegistry>,
        dependencies: Arc<CodexServiceDependencies>,
        rate_limits: CodexRateLimitFiling,
        accounts: Arc<PortRegistration<Arc<ProviderAccountRegistry>>>,
        bindings: Arc<dyn RuntimeBindingWriter>,
        account_home_lock: Arc<PortRegistration<Arc<AccountHomeLock>>>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|legs| {
            dependencies
                .switching
                .attach_renewer(CodexTokenRenewer::new(legs.clone()));
            Self {
                registry,
                dependencies,
                rate_limits,
                accounts,
                bindings,
                finished_sign_ins: Arc::default(),
                dead_renewals: Mutex::default(),
                account_home_lock,
                token_renewals: OnceLock::new(),
            }
        })
    }

    /// Drop cached state and stop this account's known services. Only a
    /// verified Codex registration can authorize a check of retained homes.
    /// Fails if withdrawal or its receipt fails.
    pub(crate) fn release_account(
        &self,
        account: &ProviderAccountId,
        owner: Option<sidekicks_contracts::provider::id::ProviderId>,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        lock(&self.dead_renewals).remove(account);
        lock(&self.finished_sign_ins).remove(account);
        let retained = owner.is_some_and(|provider| provider == DESCRIPTOR.provider_id());
        let stopping = self.registry.stop_account_services(account, retained);
        async move {
            stopping?
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?
                .map_err(DriverError::from)
        }
        .boxed()
    }

    // The account registry. Fails while it is not registered.
    fn accounts(&self) -> Result<&Arc<ProviderAccountRegistry>, DriverError> {
        self.accounts
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }
}

impl ProviderAccountLegs for CodexAccountLegs {
    fn sign_out_home<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
        progress: &'call mut ProviderSignOutProgress,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        sign_out::sign_out_codex_home(self, provider_account_id, folders, progress).boxed()
    }

    fn forget_account(
        &self,
        provider_account_id: &ProviderAccountId,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.release_account(provider_account_id, None)
    }

    fn remove_sign_in_move_leftovers<'call>(
        &'call self,
        _registry: &'call ProviderAccountRegistry,
    ) -> BoxFuture<'call, Result<Vec<io::Error>, DriverError>> {
        async { Ok(Vec::new()) }.boxed()
    }

    fn join_kept_services<'call>(
        &'call self,
        registry: &'call ProviderAccountRegistry,
    ) -> BoxFuture<'call, Result<Vec<DriverError>, DriverError>> {
        async move {
            let accounts: Vec<ProviderAccountId> = registry
                .list(Some(DESCRIPTOR.provider_id()))
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?
                .into_iter()
                .map(|account| account.account_id)
                .collect();
            Ok(self.registry.join_kept_services(&accounts).await)
        }
        .boxed()
    }

    fn observe_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderObserveLegs>> {
        Some(self)
    }

    fn usage_action_legs(&self) -> Option<&dyn ProviderUsageActionLegs> {
        Some(self)
    }

    fn memory_import_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderMemoryImportLegs>> {
        Some(self)
    }

    fn switch_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSwitchLegs>> {
        Some(self)
    }

    fn window_turn_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderWindowTurnLegs>> {
        Some(self)
    }

    fn token_limits_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenLimitsLegs>> {
        None
    }

    fn sign_in_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderSignInLegs>> {
        Some(self)
    }

    fn token_status_legs(self: Arc<Self>) -> Option<Arc<dyn ProviderTokenStatusLegs>> {
        Some(self)
    }
}

impl ProviderTokenStatusLegs for CodexAccountLegs {
    // The read runs in a folder of its own, so neither the account nor its folders are read.
    fn read_token_status<'call>(
        &'call self,
        _provider_account_id: &'call ProviderAccountId,
        _folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
    ) -> BoxFuture<'call, Result<Option<ProviderAuthMode>, DriverError>> {
        token_status::read_codex_token_status(self, token).boxed()
    }

    fn hand_resupplied_token<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            api_key::hand_resupplied_codex_key(&self.registry, provider_account_id, folders, token)
                .await
                .map_err(DriverError::from)
        }
        .boxed()
    }
}

impl ProviderObserveLegs for CodexAccountLegs {
    fn terminal_identity(
        &self,
    ) -> BoxFuture<'_, Result<Option<ObservedAccountIdentity>, DriverError>> {
        async move {
            let guest = self.registry.passive_guest().await?;
            let mut folder = self.registry.select_personal_folder(guest.as_ref()).await?;
            if folder.original().is_none() {
                return Ok(None);
            }
            // Keep the folder and connection that supplied the reading. An absent or
            // replaced terminal home must never identify the app's own service.
            let _selection = folder.selection(&self.registry, guest.as_deref()).await?;
            let purpose = PersonalFolderRead::Config;
            let held = self
                .registry
                .hold_selected_personal_service(guest.as_ref(), purpose, &folder)
                .await?;
            let service = held.service();
            let connection = service.connection()?;
            let reading = sign_in::read_signed_in_mode(&connection).await?;
            folder.verify(service, purpose).await?;
            if !Arc::ptr_eq(&connection, &service.connection()?) {
                return Ok(None);
            }
            Ok(reading.and_then(|(mode, identity)| {
                (mode == ProviderAuthMode::OauthSubscription).then_some(identity)
            }))
        }
        .boxed()
    }

    fn quota_period(
        &self,
        window: &ProviderAccountUsageWindow,
        model: &str,
    ) -> Option<QuotaPeriod> {
        limits::quota_period(window, model)
    }

    fn quota_filing(&self) -> Option<&dyn QuotaFiling> {
        Some(&self.rate_limits)
    }

    fn observe(
        &self,
        provider_account_id: ProviderAccountId,
        folders: ProviderAccountFolders,
    ) -> BoxFuture<'_, Result<ProviderObservation, DriverError>> {
        limits::observe_codex_limits(self, provider_account_id, folders).boxed()
    }

    /// No: each read runs on its own home's service, so no two reads share a process.
    fn reads_one_at_a_time(&self) -> bool {
        false
    }

    /// No: a Codex turn pushes the account's own `account/rateLimits/updated` with it, so the
    /// turn's end brings its reading and needs no read.
    fn reads_at_turn_end(&self) -> bool {
        false
    }
}

impl ProviderSignInLegs for CodexAccountLegs {
    fn start_sign_in<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        home: CredentialHome,
        arm: ProviderSignInArm,
        start: &'call mut ProviderSignInStart,
    ) -> BoxFuture<'call, Result<ProviderSignInHandle, DriverError>> {
        sign_in::start_codex_sign_in(self, provider_account_id, home, arm, start).boxed()
    }

    fn finish_sign_in(
        &self,
        provider_account_id: ProviderAccountId,
        home: Option<CredentialHome>,
    ) -> BoxFuture<'_, Result<Option<ProviderSignInObservation>, DriverError>> {
        sign_in::finish_codex_sign_in(self, provider_account_id, home).boxed()
    }
}

impl ProviderSwitchLegs for CodexAccountLegs {
    fn move_sessions(
        &self,
        to: ProviderAccountId,
        sessions: Vec<SessionToMove>,
        actor: DeviceId,
        accepted: SwitchMovesAccepted,
        report: SessionMoveReport,
    ) -> BoxFuture<'_, ()> {
        switch::move_codex_sessions(self, to, sessions, actor, accepted, report).boxed()
    }
}

impl ProviderMemoryImportLegs for CodexAccountLegs {
    fn memory_import_stores(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> io::Result<Vec<MemoryImportStore>> {
        memory::codex_memory_import_stores(self, guest)
    }
}

// The home a sign-in, sign-out or renewal on `provider_account_id`'s home, `codex_home`, holds a
// service on: the account's plain kind, whose sign-in Codex keeps in the home's own `auth.json`.
// None of them starts a process on an API-key account's home: a sign-in there is refused, only a
// ChatGPT sign-in is renewed, and a sign-out there runs on the home's lasting service.
fn account_service_home(
    provider_account_id: ProviderAccountId,
    codex_home: PathBuf,
) -> CodexServiceHome {
    CodexServiceHome {
        codex_home,
        kind: CodexHomeKind::Account(provider_account_id),
    }
}

#[cfg(test)]
mod tests;

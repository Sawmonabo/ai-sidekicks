//! A model list can only borrow windows from its own running build and original payer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::installation::CommandTarget;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::keyed_lock::KeyHold;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{CommandHome, changed_command_home, read_home_model_catalog, resolve_command_home};
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::process::{LaunchFolders, ServiceLaunchCheck};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexRequests,
};

/// Whose model catalog a dump is: the account the service runs on, else the home it ran on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CodexCatalogOwner {
    /// The account whose sign-in the dump ran under.
    Account(ProviderAccountId, Option<WslPlace>),
    /// A home that runs on no account, the person's own Codex folder among them.
    Home(PathBuf),
}

impl CodexCatalogOwner {
    /// Whose catalog `service` reads now: the account it runs on, else its home.
    fn of(service: &CodexService) -> Self {
        service.provider_account_id().map_or_else(
            || Self::Home(service.home().codex_home.clone()),
            |id| {
                Self::Account(
                    id,
                    service
                        .dependencies()
                        .guest
                        .as_ref()
                        .map(|guest| guest.place.clone()),
                )
            },
        )
    }

    /// Whether a removed account owns this reading, in any place.
    pub(crate) fn belongs_to(&self, account: &ProviderAccountId) -> bool {
        matches!(self, Self::Account(owner, _) if owner == account)
    }
}

/// All catalog work for this sign-in shares a child of the registration's withdrawal
/// token. A fresh browser sign-in revokes that child even on an unchanged account ID.
#[derive(Debug)]
pub(crate) struct CatalogCredential {
    _registration: Arc<CancellationToken>,
    /// Covers queued launches as well as reads from a synchronous session callback.
    pub(in crate::service) active: Arc<CancellationToken>,
    generation: OnceLock<CredentialGeneration>,
    ordinary_stopped: AtomicU64,
}

impl CatalogCredential {
    /// Retain the registration while a process or an estimate relies on this login.
    pub(crate) fn new(registration: Arc<CancellationToken>) -> Self {
        Self {
            active: Arc::new(registration.child_token()),
            _registration: registration,
            generation: OnceLock::new(),
            ordinary_stopped: AtomicU64::new(0),
        }
    }

    /// Withdraw grants across every service using this login, including pending reads.
    pub(crate) fn stop_ordinary_usage(&self, order: u64) {
        self.ordinary_stopped.fetch_max(order, Ordering::AcqRel);
    }

    /// The login must have been verified against the registry before filing.
    pub(crate) fn generation(&self) -> Option<CredentialGeneration> {
        self.generation
            .get()
            .copied()
            .filter(|_| !self.active.is_cancelled())
    }

    /// A reader cannot reinstate permission after a later blocked usage update.
    pub(crate) fn admits_ordinary_usage(&self, sent: u64) -> bool {
        !self.active.is_cancelled() && sent > self.ordinary_stopped.load(Ordering::Acquire)
    }

    /// A fixed service can use the home it opened, or a new login it handled itself.
    pub(in crate::service) fn fixed(service: &CodexService) -> Option<Arc<Self>> {
        let account = service.home().provider_account_id()?;
        if service.uses_handed_login() {
            return None;
        }
        Self::for_account(service, account)
    }

    /// Bind account readings to the same login lifetime as all catalog pages.
    pub(in crate::service) fn for_account(
        service: &CodexService,
        account: &ProviderAccountId,
    ) -> Option<Arc<Self>> {
        let deps = service.dependencies();
        let admission = deps.admit_command(account).ok()?;
        deps.switching
            .admissions
            .catalog_credential(account, &admission)
    }

    /// A process starting during a sign-in cannot attest which login it read.
    pub(in crate::service) fn ready(&self, service: &CodexService) -> bool {
        service
            .home()
            .provider_account_id()
            .is_some_and(|account| self.available(service, account))
    }

    /// Whether this registration can still identify the account's original sign-in.
    pub(crate) fn available(&self, service: &CodexService, account: &ProviderAccountId) -> bool {
        !self.active.is_cancelled()
            && service
                .dependencies()
                .account_home_lock
                .port()
                .is_some_and(|homes| !homes.is_signing_in(account))
    }

    /// Capture before selecting a hand's token. A failed generation check leaves the
    /// service unable to attribute quota until another confirmed hand.
    pub(in crate::service) async fn for_hand(
        service: &CodexService,
        account: &ProviderAccountId,
    ) -> Option<Arc<Self>> {
        let credential = Self::for_account(service, account)?;
        if let Err(error) = credential.verify(service, account).await {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the Codex hand could not identify its quota credential"
            );
            return None;
        }
        Some(credential)
    }

    /// A fixed process cannot borrow a more recent login from another service.
    /// A switching service carries the login captured with the reading.
    pub(crate) fn owns_reading(
        self: &Arc<Self>,
        service: &CodexService,
        account: &ProviderAccountId,
    ) -> bool {
        self.available(service, account)
            && if service.uses_handed_login() {
                service
                    .dependencies()
                    .switching
                    .quota_login(account)
                    .is_some_and(|(original, _)| Arc::ptr_eq(&original, self))
            } else {
                service
                    .catalog_credential()
                    .is_none_or(|original| Arc::ptr_eq(&original, self))
            }
    }

    /// Check the generation read for this payer against the original login. A delayed
    /// failure can outlive the service that received it, but never a replacement login.
    pub(crate) fn matches_generation(&self, current: CredentialGeneration) -> bool {
        if self.generation.get_or_init(|| current) != &current {
            self.active.cancel();
        }
        !self.active.is_cancelled()
    }

    async fn verify(
        &self,
        service: &CodexService,
        account: &ProviderAccountId,
    ) -> Result<CredentialGeneration, CodexError> {
        let current = service.dependencies().switching.generation(account).await?;
        if !self.matches_generation(current) || !self.available(service, account) {
            return Err(changed_command_home());
        }
        Ok(current)
    }
}

/// A live payer and dial are required even when the service cannot supply supplemental windows.
#[derive(Clone)]
pub(crate) struct CatalogLogin {
    /// Whose model list this is.
    pub(crate) owner: CodexCatalogOwner,
    /// Invalidated by a payment change or service withdrawal.
    pub(crate) payment: CancellationToken,
    /// Retain the account's original registration across waits.
    admission: Option<Arc<CancellationToken>>,
    credential: Option<Arc<CatalogCredential>>,
    home_verified: bool,
    /// Handed credentials have to match both the home and this particular service.
    handed: bool,
    key: Option<CancellationToken>,
    disconnected: CancellationToken,
}

impl CatalogLogin {
    /// Pin this dial and its payer before any wait. Fails if the service lost its admission.
    pub(crate) fn capture(
        service: &CodexService,
        connection: &CodexAppServerConnection,
    ) -> Result<Self, CodexError> {
        let owner = CodexCatalogOwner::of(service);
        let dependencies = service.dependencies();
        let (payment, admission, key) = match &owner {
            CodexCatalogOwner::Account(account, _) => (
                service
                    .current_payment(account, connection)
                    .ok_or_else(changed_command_home)?,
                Some(dependencies.admit_command(account)?),
                dependencies.switching.key_start(service, account),
            ),
            CodexCatalogOwner::Home(_) if !service.uses_handed_login() => {
                (dependencies.switching.withdrawing.child_token(), None, None)
            }
            CodexCatalogOwner::Home(_) => return Err(changed_command_home()),
        };
        let handed = service.uses_handed_login();
        let (credential, home_verified) = match (&owner, &admission, &key) {
            (CodexCatalogOwner::Account(account, _), Some(admission), None) => {
                let current = dependencies
                    .switching
                    .admissions
                    .catalog_credential(account, admission)
                    .ok_or_else(changed_command_home)?;
                let fixed = service.catalog_credential();
                if !handed
                    && fixed
                        .as_ref()
                        .is_some_and(|original| !Arc::ptr_eq(original, &current))
                {
                    return Err(changed_command_home());
                }
                let verified = (handed || fixed.is_some()) && current.available(service, account);
                (Some(current), verified)
            }
            _ => (None, false),
        };
        let login = Self {
            credential,
            home_verified,
            handed,
            owner,
            payment,
            admission,
            key,
            disconnected: connection.disconnected(),
        };
        login.verify(service)?;
        Ok(login)
    }

    fn same_login(&self, service: &CodexService) -> bool {
        self.verify_credential().is_ok()
            && !self.payment.is_cancelled()
            && self.owner == CodexCatalogOwner::of(service)
    }

    /// Check the generation before reading on the login that supplied the allowance.
    /// Fails if either the payer or the login has changed or cannot be verified.
    pub(crate) async fn verified_generation(
        &self,
        service: &CodexService,
        account: &ProviderAccountId,
        original: Option<&Arc<CancellationToken>>,
    ) -> Result<CredentialGeneration, CodexError> {
        let login = self.credential.as_ref().ok_or_else(changed_command_home)?;
        if !self.home_verified
            || !self.owner.belongs_to(account)
            || original.is_some_and(|original| !Arc::ptr_eq(&login.active, original))
        {
            return Err(changed_command_home());
        }
        let generation = if self.handed {
            // A browser sign-in may have replaced the registered workspace while a service
            // still carries its previous login. Resolve only the folders, without launching
            // a command or preparing a temporary database.
            let (_hold, generation) = self.hold_account(service, account).await?;
            let home = CommandHome::for_payer(service, Some(account)).await?;
            self.verify_workspace(service, &home).await?;
            generation
        } else {
            login.verify(service, account).await?
        };
        self.verify(service)?;
        Ok(generation)
    }

    async fn hold_account<'service>(
        &self,
        service: &'service CodexService,
        account: &ProviderAccountId,
    ) -> Result<(KeyHold<'service, ProviderAccountId>, CredentialGeneration), CodexError> {
        let homes = service
            .dependencies()
            .account_home_lock
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        let hold = homes.hold(account.clone()).await;
        let generation = self
            .credential
            .as_ref()
            .ok_or_else(changed_command_home)?
            .verify(service, account)
            .await?;
        self.verify(service)?;
        Ok((hold, generation))
    }

    // Compare the currently handed tokens under the home hold. A normal refresh updates the
    // hand in place, so it need not retain the token that was current when the turn began.
    async fn verify_workspace(
        &self,
        service: &CodexService,
        home: &CommandHome,
    ) -> Result<(), CodexError> {
        if !self.handed {
            return Ok(());
        }
        let CodexHomeKind::Account(account) = &home.target.kind else {
            return Err(changed_command_home());
        };
        let Some(LaunchFolders::Account(folders, _)) = home.check.as_ref().map(|c| &c.folders)
        else {
            return Err(changed_command_home());
        };
        if !self.owner.belongs_to(account)
            || !service
                .dependencies()
                .switching
                .matches_workspace(account, folders)
                .await?
        {
            return Err(changed_command_home());
        }
        Ok(())
    }

    /// Only augmentation needs the separate credential-home reader.
    fn can_read_home(&self, service: &CodexService) -> bool {
        match &self.owner {
            CodexCatalogOwner::Account(account, _) => {
                self.home_verified
                    && self
                        .credential
                        .as_ref()
                        .is_some_and(|login| login.available(service, account))
            }
            CodexCatalogOwner::Home(_) => true,
        }
    }

    /// A handed workspace also needs evidence from this exact hand. A service on the
    /// registered home can share a verified reading with another reader of that login.
    fn shares_home(&self, other: &Self) -> bool {
        match (&self.credential, &other.credential) {
            (Some(a), Some(b)) => {
                Arc::ptr_eq(a, b)
                    && !a.active.is_cancelled()
                    && (!other.handed || !self.payment.is_cancelled())
            }
            (None, None) => matches!(self.owner, CodexCatalogOwner::Home(_)),
            _ => false,
        }
    }

    /// Do not return old rows after the service has accepted a different key or payer.
    pub(crate) fn verify(&self, service: &CodexService) -> Result<(), CodexError> {
        service.dependencies().switching.check_sign_in(service)?;
        if self.disconnected.is_cancelled()
            || !self.same_login(service)
            || service.connection()?.is_closed()
        {
            return Err(changed_command_home());
        }
        Ok(())
    }

    /// Check every page on its writer, including requests waiting behind a login replacement.
    pub(crate) async fn read<T>(
        service: &CodexService,
        connection: &CodexAppServerConnection,
        account: &ProviderAccountId,
        read: impl AsyncFnOnce(CodexRequests<'_>) -> Result<T, DriverError>,
    ) -> Result<(Self, T), DriverError> {
        let mut login = Self::capture(service, connection)?;
        if !login.owner.belongs_to(account) {
            return Err(changed_command_home().into());
        }
        if login.home_verified
            && let Some(credential) = &login.credential
        {
            login.home_verified = credential.verify(service, account).await.is_ok();
        }
        let result = login
            .read_selected(
                service,
                connection,
                Instant::now() + CODEX_REQUEST_TIMEOUT,
                read,
            )
            .await?;
        Ok((login, result))
    }

    /// Use the original login's guards for every request, even after a wait for admission.
    /// Fails on replacement or read failure. The deadline bounds queueing only.
    pub(crate) async fn read_selected<T>(
        &self,
        service: &CodexService,
        connection: &CodexAppServerConnection,
        deadline: Instant,
        read: impl AsyncFnOnce(CodexRequests<'_>) -> Result<T, DriverError>,
    ) -> Result<T, DriverError> {
        self.verify(service)?;
        if !std::ptr::eq(service.connection()?.as_ref(), connection) {
            return Err(changed_command_home().into());
        }
        let guards = self.guards(true);
        let check = service.launch_check();
        let requests = CodexRequests::selected(
            connection,
            &guards,
            check.as_ref().map(|check| &check.folders),
            deadline,
        );
        // A hand can be changing before its reply withdraws the old payment. Let an
        // outstanding switch win without holding it behind a catalog page or an answer.
        let hold = || {
            let CodexCatalogOwner::Account(account, _) = &self.owner else {
                return Err(changed_command_home());
            };
            service.check_selected_home()?;
            let lease = service.hold_existing_payer(account, connection)?;
            if service.dependencies().switching.held_login().is_some() {
                return Err(changed_command_home());
            }
            Ok(lease)
        };
        let requests = if self.handed {
            requests.for_payer(&hold)?
        } else {
            requests
        };
        let result = read(requests).await?;
        self.verify(service)?;
        Ok(result)
    }

    /// Guards that outlive the service used for a temporary read.
    pub(crate) fn credential_guards(&self) -> impl Iterator<Item = &CancellationToken> {
        self.key
            .iter()
            .chain(self.admission.as_deref())
            .chain(self.credential.as_ref().map(|login| login.active.as_ref()))
    }

    /// A picker or draft may outlive its temporary service, never a revoked registration,
    /// key or browser login. Missing evidence for a supplemental command is independent.
    pub(crate) fn verify_credential(&self) -> Result<(), CodexError> {
        if self
            .credential_guards()
            .any(CancellationToken::is_cancelled)
        {
            return Err(changed_command_home());
        }
        Ok(())
    }

    /// A scratch calibration may outlive a temporary reader, never an account withdrawal.
    pub(crate) fn guards(&self, keep_dial: bool) -> Vec<&CancellationToken> {
        let mut guards = vec![&self.payment];
        guards.extend(self.credential_guards());
        if keep_dial {
            guards.push(&self.disconnected);
        }
        guards
    }

    /// A CLI command cannot inherit an in-memory API key. A joined service also lacks proof
    /// of its original installation. Both can still answer their own model/list requests.
    pub(crate) fn selection(
        &self,
        service: &CodexService,
        connection: &Arc<CodexAppServerConnection>,
    ) -> Option<CatalogSelection> {
        if !self.can_read_home(service) {
            return None;
        }
        let (target, version) = service.catalog_build(connection)?;
        let selection = CatalogSelection {
            login: self.clone(),
            target,
            provider_version: version.report.parsed_version,
        };
        selection.is_current(service).then_some(selection)
    }
}

/// The installation and login that can supply a supplemental command.
#[derive(Clone)]
pub(crate) struct CatalogSelection {
    /// The account registration and original dial.
    pub(crate) login: CatalogLogin,
    /// The installation that started this process, including any vendor binary.
    pub(crate) target: Arc<CommandTarget>,
    /// Only identified versions can share measurements.
    pub(crate) provider_version: Option<String>,
}

impl CatalogSelection {
    /// A cache hit needs the same credential, plus the same process for a handed login.
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.target == other.target
            && self.provider_version == other.provider_version
            && self.login.shares_home(&other.login)
            && (!other.login.handed || Arc::ptr_eq(&self.target, &other.target))
    }

    /// Measurements belong to the exact credential generation, native binary and catalog text.
    pub(crate) fn digest(&self, dump: &str) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        hash.update(&self.target.execution);
        if let Some(generation) = self
            .login
            .credential
            .as_ref()
            .and_then(|id| id.generation.get())
        {
            hash.update(&generation.get().to_le_bytes());
        }
        hash.update(dump.as_bytes()).finalize()
    }

    /// Start a read independent of a picker request.
    pub(crate) fn current(service: &CodexService) -> Option<Self> {
        let connection = service.connection().ok()?;
        CatalogLogin::capture(service, &connection)
            .ok()?
            .selection(service, &connection)
    }

    /// Reject account and service replacement, even if their names or versions coincide.
    pub(crate) fn is_current(&self, service: &CodexService) -> bool {
        self.login.can_read_home(service)
            && self.login.verify(service).is_ok()
            && service.connection().is_ok_and(|connection| {
                !connection.is_closed()
                    && service
                        .catalog_build(&connection)
                        .is_some_and(|(target, version)| {
                            Arc::ptr_eq(&self.target, &target)
                                && self.provider_version == version.report.parsed_version
                        })
            })
    }

    /// A temporary reader stops when its caller leaves. A calibration on a separate scratch
    /// home may finish after that normal stop, provided the original payer remains valid.
    pub(crate) fn can_measure(&self, service: &CodexService) -> bool {
        self.is_current(service)
            || (service.kind() == CodexServiceKind::Transient
                && service.connection().is_err()
                && self.login.can_read_home(service)
                && self.login.same_login(service))
    }

    /// The payer token separately covers service withdrawal. Keep the dial through dispatch too,
    /// except for a scratch measurement made after releasing a temporary reader.
    pub(crate) fn bind(&self, check: &mut ServiceLaunchCheck, keep_dial: bool) {
        check.admission = self
            .login
            .credential
            .as_ref()
            .map(|login| Arc::clone(&login.active));
        if keep_dial {
            check.withdrawing = self.login.disconnected.clone();
        }
    }

    /// A command selected now may already name the next installation or another guest.
    pub(crate) fn verify_command(
        &self,
        service: &CodexService,
        executable: &ResolvedProviderExecutable,
    ) -> Result<(), CodexError> {
        let same_place = match (&service.dependencies().guest, &executable.guest) {
            (None, None) => true,
            (Some(owner), Some(selected)) => owner.shares_storage(selected),
            _ => false,
        };
        if !same_place
            || !executable
                .selection
                .as_ref()
                .is_some_and(|selection| selection.target == self.target)
        {
            return Err(CodexError::Transport {
                detail: "The selected command no longer matches the running Codex service."
                    .to_owned(),
                cause: None,
            });
        }
        Ok(())
    }

    /// Run the supplemental dump only on the service's selected installation and home.
    pub(crate) async fn read(&self, service: &CodexService) -> Result<String, CodexError> {
        if !self.is_current(service) {
            return Err(changed_command_home());
        }
        let dependencies = service.dependencies();
        let provider_account_id = match &self.login.owner {
            CodexCatalogOwner::Account(account, _) => Some(account),
            CodexCatalogOwner::Home(_) => None,
        };
        let _hold = if let Some(account) = provider_account_id {
            let (hold, _) = self.login.hold_account(service, account).await?;
            Some(hold)
        } else {
            None
        };
        let mut home = resolve_command_home(service, provider_account_id).await?;
        if let Some(check) = &mut home.check {
            self.bind(check, true);
        }
        let result = async {
            self.login.verify_workspace(service, &home).await?;
            let executable = home
                .executable(dependencies, dependencies.guest.as_ref())
                .await
                .map_err(CodexError::Driver)?;
            self.verify_command(service, &executable)?;
            if !self.is_current(service) {
                return Err(changed_command_home());
            }
            read_home_model_catalog(
                dependencies,
                &executable,
                &home,
                Some(&self.login.payment),
                None,
            )
            .await
        }
        .await;
        if let Some(database) = home.database {
            database.remove().await;
        }
        if !self.is_current(service) {
            return Err(changed_command_home());
        }
        result
    }
}

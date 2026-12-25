//! The provider account registry: the accounts this machine runs providers on, one row each in
//! `provider_accounts`, read on the daemon's read connections and written only through its
//! database writer, each act one write.
//!
//! - A new account's id and home are minted at its sign-in's start and held in memory; only an
//!   admission, once a sign-in or status read found it signed in, writes its row. The home is
//!   always the one minted under the data folder: no act takes a path from a caller.
//! - Making an account current clears the provider's mark, then sets it, in one write, so no
//!   reader sees two current accounts or none.
//! - The generation rises when a probe sees the account cross into or out of being signed in from
//!   the last reading that could tell, in the same statement that stores the reading; a reading
//!   that cannot tell crosses nothing, and the background observer stores its reading and never
//!   moves the generation. A home reset always raises it, with the sign-in stored as gone.
//! - An account's place on the limits read's throttle ladder is kept on its row, so a restart
//!   resumes a hold where it stood.
//! - The limit resets an account can redeem are kept from its last limits read, none where that
//!   read carried no count.
//! - An account's one memory import is kept on its row once it has run.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::ErrorCode;
use rusqlite::types::{Type, Value};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::{
    BillingMode, CredentialGeneration, DisplayLabel, PROVIDER_ACCOUNT_DISPLAY_LABEL_MAX_LEN,
    ProviderAccountHealthState, ProviderAccountId, ProviderAccountMemoryImportOutcome,
    ProviderAccountNotification, ProviderAuthMode,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::Spawner;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::random_hex::random_hex;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, StatementResult, WriteStatement, nullable_text_binding,
    text_binding,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

use self::record::{query_accounts, query_registered_account};
use crate::account::credential_home::marks::{clear_minted_mark, mark_minted};
use crate::account::credential_home::{
    ACCOUNT_SIGN_OUT_BOUND, CredentialHome, create_credential_home, remove_unadmitted_home,
};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observed_auth_modes::ObservedAuthModes;
use crate::account::sign_in::ProviderAccountNotificationPublisher;
use crate::driver::contract::account::{ObservedAccountIdentity, ProviderAccountLegs};
use crate::driver::{ProviderDescriptor, ProviderDescriptorLookup};
use crate::wsl::{GuestHome, prepare_home};

mod health;
pub(crate) mod read_hold;
pub mod record;
pub mod removal;

/// The statements the account plane prepares on a read connection: every account, a provider's
/// accounts, one account, every account id with its removal intent, the workflow runs waiting on
/// an account, the stored quota readings, one account's read hold, and the window start's two, an
/// account's window resets and its last window-start turn.
pub const PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY: usize = 9;

// The random bytes of a minted account id, written as hexadecimal.
const ACCOUNT_ID_BYTES: usize = 16;

// The provider's first account becomes its current one; a later one leaves the mark where it is.
static INSERT_ACCOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO provider_accounts (account_id, provider, display_label, display_label_folded,
                                       credential_home_path, billing_mode, is_default,
                                       health_state, health_observed_at, known_health_state,
                                       observed_auth_mode, created_at, updated_at)
  SELECT @account_id, @provider, @display_label, @display_label_folded, @credential_home_path,
         @billing_mode,
         NOT EXISTS (SELECT 1 FROM provider_accounts WHERE provider = @provider AND is_default = 1),
         @health_state, @health_observed_at, {KNOWN_HEALTH_STATE_SQL}, @observed_auth_mode,
         {DATABASE_NOW_SQL}, {DATABASE_NOW_SQL}"
    )
});

static CLEAR_CURRENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET is_default = 0, updated_at = {DATABASE_NOW_SQL}
   WHERE is_default = 1
     AND account_id != @account_id
     AND provider = (SELECT provider FROM provider_accounts WHERE account_id = @account_id)"
    )
});

static SET_CURRENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET is_default = 1, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

// The state a reading leaves as the last one that told: its own, unless it could not tell.
const KNOWN_HEALTH_STATE_SQL: &str =
    "CASE WHEN @health_state IS @indeterminate THEN NULL ELSE @health_state END";

// A replaced token is a new credential for the same account, so its generation rises once here
// and the status read that admitted it is stored with it, never crossing the probe's rule again.
static RECORD_TOKEN_REPLACEMENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET credential_generation = credential_generation + 1,
         health_state = @health_state,
         health_observed_at = @health_observed_at,
         known_health_state = COALESCE({KNOWN_HEALTH_STATE_SQL}, known_health_state),
         observed_auth_mode = @observed_auth_mode,
         logged_in_at = NULL,
         sign_in_needed_at_estimate = NULL,
         last_refresh_observed_at = NULL,
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

static RECORD_RESET_CREDITS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET reset_credits_available = @reset_credits_available, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

static RECORD_MEMORY_IMPORT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET memory_import_outcome = @outcome, memory_import_count = @count,
         memory_imported_at = @imported_at, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

// Whether another account of the provider holds the folded name, as the unique name compares it.
const DISPLAY_LABEL_HELD_SQL: &str = "SELECT EXISTS (SELECT 1 FROM provider_accounts \
     WHERE provider = ?1 AND display_label_folded = ?2 AND account_id != ?3)";

static CHANGE_SETTINGS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET display_label = COALESCE(@display_label, display_label),
         display_label_folded = COALESCE(@display_label_folded, display_label_folded),
         billing_mode = COALESCE(@billing_mode, billing_mode),
         probe_enabled = COALESCE(@probe_enabled, probe_enabled),
         window_start_enabled = COALESCE(@window_start_enabled, window_start_enabled),
         wake_for_window_start_enabled =
           COALESCE(@wake_for_window_start_enabled, wake_for_window_start_enabled),
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

/// A new account's id and credential home, held until the registry commits its row or
/// [`ProviderAccountRegistry::abandon`] removes the home.
#[derive(Debug)]
pub struct MintedAccount {
    account_id: ProviderAccountId,
    provider: ProviderId,
    home: CredentialHome,
}

/// One observation of an account's health: the state and when it was seen, always together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthObservation {
    /// The state seen.
    pub state: ProviderAccountHealthState,
    /// When it was seen.
    pub observed_at: WireInstant,
}

/// Who took a health observation: a probe, whose crossing of the signed-in boundary moves the
/// generation, or the background observer, whose crossing never does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthObserver {
    /// The probe verb, the person's `Check now`, or a sign-in's status read.
    Probe,
    /// The background observer's cadence.
    Background,
}

/// What an admission writes beside the minted id and home: how the account is charged, the
/// observation that admitted it, if any, and what that observation saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountAdmission {
    /// The name the person typed for a pasted-token account, `None` for one its provider names.
    pub display_label: Option<DisplayLabel>,
    /// How the account is charged.
    pub billing_mode: BillingMode,
    /// The observation that found it signed in; `None` for an account registered before any
    /// sign-in, which its own sign-in or the observer reads next.
    pub health: Option<HealthObservation>,
    /// The mode the provider's own status read reported, `None` where none was observed.
    pub observed_auth_mode: Option<ProviderAuthMode>,
}

/// The per-account settings `provider.account.update` changes; `None` leaves one as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountSettingsChange {
    /// A new name for an account added from a pasted token or API key; the row refuses one on
    /// any other account, so the caller checks that first.
    pub display_label: Option<DisplayLabel>,
    /// How the account is charged.
    pub billing_mode: Option<BillingMode>,
    /// The background observer's opt-out.
    pub probe_enabled: Option<bool>,
    /// Start each usage window as it opens.
    pub window_start_enabled: Option<bool>,
    /// Wake the machine for a window that resets while it sleeps.
    pub wake_for_window_start_enabled: Option<bool>,
}

/// The name the person typed for an account added from a pasted token or API key.
pub type StoredDisplayLabel = FreeFormText<PROVIDER_ACCOUNT_DISPLAY_LABEL_MAX_LEN>;

/// One registered account as the registry stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is one setting or mark the account's row stores"
)]
pub struct RegisteredAccount {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// Its provider.
    pub provider: ProviderId,
    /// Its credential home.
    pub credential_home: CredentialHome,
    /// Distributions with a local configuration folder, in order of first use.
    pub distribution_homes: Vec<WslPlace>,
    /// Its credential generation.
    pub credential_generation: CredentialGeneration,
    /// How it is charged.
    pub billing_mode: BillingMode,
    /// Whether it is its provider's current account.
    pub is_default: bool,
    /// Its last stored observation, `None` until one is made.
    pub health: Option<HealthObservation>,
    /// The background observer's opt-out.
    pub probe_enabled: bool,
    /// Start each usage window as it opens.
    pub window_start_enabled: bool,
    /// Wake the machine for a window that resets while it sleeps.
    pub wake_for_window_start_enabled: bool,
    /// The mode the provider's own status output last reported, `None` until one is observed.
    pub observed_auth_mode: Option<ProviderAuthMode>,
    /// The name the person typed for a pasted-token account, `None` for one its provider names.
    pub display_label: Option<StoredDisplayLabel>,
    /// The identity the provider last reported, each member kept from the read that reported it.
    pub observed_identity: ObservedAccountIdentity,
    /// When the home's credential was issued, `None` where nothing produced the time.
    pub signed_in_at: Option<WireInstant>,
    /// When the provider expects this login to end, where it reports an estimate.
    pub sign_in_needed_at_estimate: Option<WireInstant>,
    /// When the credential was last seen renewed, `None` for none seen.
    pub last_refresh_observed_at: Option<WireInstant>,
    /// The account's one memory import, `None` until it has run.
    pub memory_import: Option<ProviderAccountMemoryImportOutcome>,
}

/// The registry of provider accounts, over the daemon's read connections and its one writer; it
/// holds no write handle of its own.
pub struct ProviderAccountRegistry {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    data_folder: PathBuf,
    observed_auth_modes: Arc<ObservedAuthModes>,
    find_descriptor: ProviderDescriptorLookup,
    publisher: Option<Arc<dyn ProviderAccountNotificationPublisher>>,
}

/// A stored value its type refuses: a damaged row, never a caller's input.
#[derive(Debug, thiserror::Error)]
#[error("the stored {0} is not valid")]
pub(crate) struct StoredValueRefused(pub(crate) &'static str);

impl ProviderAccountRegistry {
    /// A registry reading through `reads`, writing through `writer`, and minting homes under
    /// `data_folder`, the daemon's absolute data folder, each furnished as its provider's
    /// descriptor, found through `find_descriptor`, names.
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        data_folder: PathBuf,
        find_descriptor: ProviderDescriptorLookup,
    ) -> Self {
        Self {
            reads,
            writer,
            data_folder,
            observed_auth_modes: Arc::default(),
            find_descriptor,
            publisher: None,
        }
    }

    /// Publishes the account's updated home list when a distribution creates its first home.
    #[must_use]
    pub fn with_notification_publisher(
        mut self,
        publisher: Arc<dyn ProviderAccountNotificationPublisher>,
    ) -> Self {
        self.publisher = Some(publisher);
        self
    }

    /// The cached kind of sign-in of each account, which this registry's writes of it drop.
    pub fn observed_auth_modes(&self) -> Arc<ObservedAuthModes> {
        Arc::clone(&self.observed_auth_modes)
    }

    /// Assign a fresh id and make the home and recovery mark before registration.
    /// Fails if randomness, the mark, or the home is unavailable.
    pub async fn mint(
        &self,
        provider: ProviderId,
    ) -> Result<MintedAccount, ProviderAccountRegistryError> {
        let account_id = ProviderAccountId::new(
            random_hex(ACCOUNT_ID_BYTES).map_err(ProviderAccountRegistryError::Mint)?,
        )
        .expect("a hexadecimal id of a fixed length is an account id");
        let data_folder = self.data_folder.clone();
        let descriptor = self.provider_descriptor(&provider);
        run_on_blocking_thread(move || {
            // Mark first so a stopped start never leaves an unidentifiable home.
            mark_minted(&data_folder, &account_id, &provider)?;
            let home = match create_credential_home(&data_folder, descriptor, &account_id) {
                Ok(home) => home,
                Err(error) => {
                    if let Err(cleanup) = clear_minted_mark(&data_folder, &account_id) {
                        tracing::warn!(
                            error = &cleanup as &(dyn std::error::Error + 'static),
                            "the mark of a failed home creation remains for recovery"
                        );
                    }
                    return Err(error);
                }
            };
            Ok(MintedAccount {
                account_id,
                provider,
                home,
            })
        })
        .await
        .map_err(ProviderAccountRegistryError::from)
    }

    /// Admits a test account and reads the row for the fixture.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn admit(
        &self,
        minted: &MintedAccount,
        admission: &AccountAdmission,
    ) -> Result<RegisteredAccount, ProviderAccountRegistryError> {
        self.admit_registration(minted, admission).await?;
        self.read(minted.account_id.clone()).await
    }

    /// Registers a new account, making it current if its provider has none.
    /// Only a failed write leaves the caller responsible for abandoning the home.
    pub async fn admit_registration(
        &self,
        minted: &MintedAccount,
        admission: &AccountAdmission,
    ) -> Result<(), ProviderAccountRegistryError> {
        self.write_admission(minted, admission, None).await
    }

    // Callers discard the home and any sealed token on failure, so a read must follow separately.
    async fn write_admission(
        &self,
        minted: &MintedAccount,
        admission: &AccountAdmission,
        login_details: Option<WriteStatement>,
    ) -> Result<(), ProviderAccountRegistryError> {
        let home_path = minted.home.path().to_string_lossy();
        let display_label = admission.display_label.as_ref().map(DisplayLabel::as_str);
        let display_label_folded = display_label.map(fold_name);
        let mut statements = vec![WriteStatement {
            sql: Cow::Borrowed(INSERT_ACCOUNT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", minted.account_id.as_str()),
                text_binding("@provider", minted.provider.as_str()),
                nullable_text_binding("@display_label", display_label),
                nullable_text_binding("@display_label_folded", display_label_folded.as_deref()),
                text_binding("@credential_home_path", &home_path),
                text_binding("@billing_mode", admission.billing_mode.into()),
                nullable_text_binding(
                    "@health_state",
                    admission.health.as_ref().map(|health| health.state.into()),
                ),
                nullable_text_binding(
                    "@health_observed_at",
                    admission
                        .health
                        .as_ref()
                        .map(|health| health.observed_at.as_str()),
                ),
                nullable_text_binding(
                    "@observed_auth_mode",
                    admission.observed_auth_mode.map(<&'static str>::from),
                ),
                text_binding(
                    "@indeterminate",
                    ProviderAccountHealthState::Indeterminate.into(),
                ),
            ]),
            expected_row_count: Some(1),
        }];
        statements.extend(login_details);
        self.writer
            .write(statements)
            .await
            .map_err(label_refusal_or_failure)?;
        // The row names the home now, so a start's sweep keeps it with its mark or without.
        let data_folder = self.data_folder.clone();
        let account_id = minted.account_id.clone();
        if let Err(error) =
            run_on_blocking_thread(move || clear_minted_mark(&data_folder, &account_id)).await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "an admitted account's home kept its minted mark; the next start clears it"
            );
        }
        Ok(())
    }

    /// Records the first successful use in a distribution. Concurrent starts append and
    /// publish once. Fails if the account was removed while the distribution started.
    pub(crate) async fn record_distribution_home(
        &self,
        account: &RegisteredAccount,
        place: &WslPlace,
    ) -> Result<(), ProviderAccountRegistryError> {
        if account.distribution_homes.contains(place) {
            return Ok(());
        }
        let written = self
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE provider_accounts
                    SET distribution_homes = json_insert(distribution_homes, '$[#]',
                                                         json_object('distro', @distro))
                  WHERE account_id = @account AND removal_intent = 0
                    AND NOT EXISTS(SELECT 1 FROM json_each(distribution_homes)
                                    WHERE json_extract(value, '$.distro') = @distro)",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@distro", place.distro.as_str()),
                    text_binding("@account", account.account_id.as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        let updated = self.read(account.account_id.clone()).await?;
        if written[0].row_count != 0
            && let Some(publisher) = &self.publisher
        {
            publisher.publish(ProviderAccountNotification::AccountChanged {
                account: updated.to_provider_account(),
            });
        }
        Ok(())
    }

    /// Prepares and records each installed copy's home before copying memory, even where no
    /// session has run yet. Fails if any home is unreachable.
    pub(super) async fn memory_import_homes(
        &self,
        spawner: &Spawner,
        account: &RegisteredAccount,
    ) -> std::io::Result<Vec<Option<Arc<GuestHome>>>> {
        let places = crate::installation::import_places(spawner, &self.reads, &account.provider)
            .await
            .map_err(std::io::Error::other)?;
        if places.is_empty() {
            // A missing installation must not consume the account's one import.
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No installation was available to read the provider's memory.",
            ));
        }
        let descriptor = self
            .provider_descriptor(&account.provider)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let mut destinations = Vec::with_capacity(places.len());
        for place in places {
            let guest = match place {
                None => None,
                Some(place) => Some(Arc::new(
                    prepare_home(
                        spawner,
                        &place,
                        descriptor,
                        Some((self, &account.account_id)),
                    )
                    .await?,
                )),
            };
            destinations.push(guest);
        }
        Ok(destinations)
    }

    /// The daemon's data folder, which holds every home and the agents' shared memory.
    pub(super) fn data_folder(&self) -> &Path {
        &self.data_folder
    }

    /// The descriptor of `provider`, which names what its accounts' homes hold; `None` for a
    /// provider the registry's lookup does not find.
    pub fn provider_descriptor(
        &self,
        provider: &ProviderId,
    ) -> Option<&'static ProviderDescriptor> {
        (self.find_descriptor)(provider.as_str())
    }

    /// Signs out the home of `minted`, an account no sign-in admitted, through its provider's
    /// entry in `legs`, where its provider ran there, and removes it, then its mark. A home whose
    /// sign-out or removal fails stays with its mark, logged, for the next start to sweep. Fails
    /// when a removed home's mark cannot be cleared, which the next start then clears.
    pub async fn abandon(
        &self,
        minted: MintedAccount,
        legs: Option<&HashMap<ProviderId, Arc<dyn ProviderAccountLegs>>>,
    ) -> Result<(), ProviderAccountRegistryError> {
        let (bound, provider, home) = (ACCOUNT_SIGN_OUT_BOUND, &minted.provider, &minted.home);
        let descriptor = self.provider_descriptor(provider);
        let account_id = &minted.account_id;
        if !remove_unadmitted_home(account_id, provider, descriptor, home, legs, bound).await {
            return Ok(());
        }
        let data_folder = self.data_folder.clone();
        run_on_blocking_thread(move || clear_minted_mark(&data_folder, &minted.account_id))
            .await
            .map_err(ProviderAccountRegistryError::from)
    }

    /// Every registered account, or `provider`'s alone, oldest first. Fails when the accounts
    /// cannot be read.
    pub async fn list(
        &self,
        provider: Option<ProviderId>,
    ) -> Result<Vec<RegisteredAccount>, ProviderAccountRegistryError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                query_accounts(connection, provider.as_ref())
            })
            .await
    }

    /// The registered account `account_id`. Fails with
    /// [`ProviderAccountRegistryError::NotFound`] for an account not registered or being removed,
    /// and when it cannot be read.
    pub async fn read(
        &self,
        account_id: ProviderAccountId,
    ) -> Result<RegisteredAccount, ProviderAccountRegistryError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                query_registered_account(connection, &account_id)?
                    .ok_or(ProviderAccountRegistryError::NotFound)
            })
            .await
    }

    /// Makes `account_id` its provider's current account: the provider's mark cleared, then set
    /// on it, in one write. Fails with [`ProviderAccountRegistryError::NotFound`] for an account
    /// not registered or being removed, and with [`ProviderAccountRegistryError::CurrentConflict`]
    /// when the one-current index refuses the mark; either keeps the old mark.
    pub async fn make_current(
        &self,
        account_id: ProviderAccountId,
    ) -> Result<RegisteredAccount, ProviderAccountRegistryError> {
        let bindings =
            StatementBindings::Named(vec![text_binding("@account_id", account_id.as_str())]);
        self.writer
            .write(vec![
                WriteStatement {
                    sql: Cow::Borrowed(CLEAR_CURRENT_SQL.as_str()),
                    bindings: bindings.clone(),
                    expected_row_count: None,
                },
                WriteStatement {
                    sql: Cow::Borrowed(SET_CURRENT_SQL.as_str()),
                    bindings,
                    expected_row_count: Some(1),
                },
            ])
            .await
            .map_err(current_refusal_or_failure)?;
        self.read(account_id).await
    }

    /// Stores a replaced token's admission on `account_id`: its generation raised by one, with
    /// `health` and `observed_auth_mode` from the status read that admitted the token, in one
    /// write. Fails with [`ProviderAccountRegistryError::NotFound`] for an account not registered
    /// or being removed, keeping nothing.
    pub(super) async fn record_token_replacement(
        &self,
        account_id: &ProviderAccountId,
        health: &HealthObservation,
        observed_auth_mode: ProviderAuthMode,
    ) -> Result<(), ProviderAccountRegistryError> {
        let statements = vec![WriteStatement {
            sql: Cow::Borrowed(RECORD_TOKEN_REPLACEMENT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", account_id.as_str()),
                text_binding("@health_state", health.state.into()),
                text_binding("@health_observed_at", health.observed_at.as_str()),
                text_binding("@observed_auth_mode", observed_auth_mode.into()),
                text_binding(
                    "@indeterminate",
                    ProviderAccountHealthState::Indeterminate.into(),
                ),
            ]),
            expected_row_count: Some(1),
        }];
        // The caller rolls back the keychain on write failure. Keep a read after commit separate.
        self.observed_auth_modes
            .write_and_forget(&self.writer, account_id, statements)
            .await
            .map(drop)
            .map_err(refusal_or_failure)
    }

    /// Stores `available`, the limit resets `account_id` can redeem as its last limits read
    /// counted them, `None` where the read carried no count. Fails with
    /// [`ProviderAccountRegistryError::NotFound`] for an account not registered or being removed.
    pub async fn record_reset_credits(
        &self,
        account_id: &ProviderAccountId,
        available: Option<u32>,
    ) -> Result<(), ProviderAccountRegistryError> {
        self.write(vec![WriteStatement {
            sql: Cow::Borrowed(RECORD_RESET_CREDITS_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", account_id.as_str()),
                (
                    Cow::Borrowed("@reset_credits_available"),
                    available.map_or(Value::Null, |count| Value::Integer(i64::from(count))),
                ),
            ]),
            expected_row_count: Some(1),
        }])
        .await
        .map(drop)
    }

    /// Stores `outcome` as `account_id`'s one memory import. Fails with
    /// [`ProviderAccountRegistryError::NotFound`] for an account not registered or being removed.
    pub(super) async fn record_memory_import(
        &self,
        account_id: &ProviderAccountId,
        outcome: &ProviderAccountMemoryImportOutcome,
    ) -> Result<(), ProviderAccountRegistryError> {
        let (count, imported_at) = match outcome {
            ProviderAccountMemoryImportOutcome::Imported { count, imported_at } => (
                Value::Integer(i64::try_from(count.get()).expect("a safe integer fits an i64")),
                Some(imported_at.as_str()),
            ),
            ProviderAccountMemoryImportOutcome::NothingToImport {} => (Value::Null, None),
        };
        self.write(vec![WriteStatement {
            sql: Cow::Borrowed(RECORD_MEMORY_IMPORT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", account_id.as_str()),
                text_binding("@outcome", outcome.into()),
                (Cow::Borrowed("@count"), count),
                nullable_text_binding("@imported_at", imported_at),
            ]),
            expected_row_count: Some(1),
        }])
        .await
        .map(drop)
    }

    /// Refuses [`ProviderAccountRegistryError::DisplayLabelTaken`] where another account of
    /// `provider` than `account_id`, one being removed among them, holds `display_label`'s fold,
    /// which a rename to it would break. Fails when the accounts cannot be read.
    pub async fn check_display_label_free(
        &self,
        provider: ProviderId,
        account_id: ProviderAccountId,
        display_label: &DisplayLabel,
    ) -> Result<(), ProviderAccountRegistryError> {
        let folded = fold_name(display_label.as_str());
        let is_held = self
            .reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .prepare_cached(DISPLAY_LABEL_HELD_SQL)?
                    .query_row(
                        (provider.as_str(), folded.as_str(), account_id.as_str()),
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(ProviderAccountRegistryError::from)
            })
            .await?;
        if is_held {
            return Err(ProviderAccountRegistryError::DisplayLabelTaken);
        }
        Ok(())
    }

    /// Changes `account_id`'s settings as `change` names and answers the account. Fails with
    /// [`ProviderAccountRegistryError::NotFound`] for an account not registered or being removed,
    /// and with [`ProviderAccountRegistryError::DisplayLabelTaken`] for a name another account of
    /// the provider holds.
    pub async fn change_settings(
        &self,
        account_id: ProviderAccountId,
        change: AccountSettingsChange,
    ) -> Result<RegisteredAccount, ProviderAccountRegistryError> {
        let display_label = change.display_label.as_ref().map(DisplayLabel::as_str);
        let display_label_folded = display_label.map(fold_name);
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(CHANGE_SETTINGS_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    text_binding("@account_id", account_id.as_str()),
                    nullable_text_binding("@display_label", display_label),
                    nullable_text_binding("@display_label_folded", display_label_folded.as_deref()),
                    nullable_text_binding(
                        "@billing_mode",
                        change.billing_mode.map(<&'static str>::from),
                    ),
                    switch_binding("@probe_enabled", change.probe_enabled),
                    switch_binding("@window_start_enabled", change.window_start_enabled),
                    switch_binding(
                        "@wake_for_window_start_enabled",
                        change.wake_for_window_start_enabled,
                    ),
                ]),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(label_refusal_or_failure)?;
        self.read(account_id).await
    }

    // Runs `statements` as one write, a refused count answering that no registered account
    // matched.
    async fn write(
        &self,
        statements: Vec<WriteStatement>,
    ) -> Result<Vec<StatementResult>, ProviderAccountRegistryError> {
        self.writer
            .write(statements)
            .await
            .map_err(refusal_or_failure)
    }
}

impl RegisteredAccount {
    /// Whether the account signs in with a pasted token or API key, which cannot refresh itself
    /// and is replaced only by pasting a new one; an unrecognized or unobserved mode is not.
    pub fn has_pasted_credential(&self) -> bool {
        match self.observed_auth_mode {
            Some(ProviderAuthMode::OauthToken | ProviderAuthMode::ApiKey) => true,
            Some(
                ProviderAuthMode::OauthSubscription
                | ProviderAuthMode::External
                | ProviderAuthMode::None
                | ProviderAuthMode::Unknown,
            )
            | None => false,
        }
    }
}

impl MintedAccount {
    /// The account's minted id.
    pub fn account_id(&self) -> &ProviderAccountId {
        &self.account_id
    }

    /// The provider the account signs in to.
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// The home its sign-in runs in.
    pub fn home(&self) -> &CredentialHome {
        &self.home
    }
}

/// Check the exact registry spelling so recovery cannot delete through an alias.
pub(super) fn is_minted_id(account: &ProviderAccountId) -> bool {
    let id = account.as_str();
    id.len() == ACCOUNT_ID_BYTES * 2
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

// A statement that matched no registered account, or the write's own failure.
pub(super) fn refusal_or_failure(error: WriteError) -> ProviderAccountRegistryError {
    if error.refused_statement_index().is_some() {
        ProviderAccountRegistryError::NotFound
    } else {
        ProviderAccountRegistryError::Write(error)
    }
}

// The current mark's write: the one constraint it can break is the one-current index.
fn current_refusal_or_failure(error: WriteError) -> ProviderAccountRegistryError {
    if is_constraint_failure(&error) {
        ProviderAccountRegistryError::CurrentConflict
    } else {
        refusal_or_failure(error)
    }
}

// A write naming an account: the one constraint it can break is the unique typed name, since the
// rest hold by construction (a minted id and home, a default only where none is).
fn label_refusal_or_failure(error: WriteError) -> ProviderAccountRegistryError {
    if is_constraint_failure(&error) {
        ProviderAccountRegistryError::DisplayLabelTaken
    } else {
        refusal_or_failure(error)
    }
}

// Whether a statement of the write broke a constraint.
fn is_constraint_failure(error: &WriteError) -> bool {
    error.failed_statement().is_some_and(|(_, failure)| {
        failure.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
    })
}

fn switch_binding(name: &'static str, switch: Option<bool>) -> (Cow<'static, str>, Value) {
    (
        Cow::Borrowed(name),
        switch.map_or(Value::Null, |switch| Value::Integer(i64::from(switch))),
    )
}

/// The generation `stored` in the column at `index`; one below 1 or past 2^53 − 1 is refused as
/// a damaged row.
pub fn credential_generation(index: usize, stored: i64) -> rusqlite::Result<CredentialGeneration> {
    u64::try_from(stored)
        .ok()
        .and_then(CredentialGeneration::new)
        .ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                Type::Integer,
                Box::new(StoredValueRefused("credential generation")),
            )
        })
}

/// A registry over the test `database` with homes minted under `data_folder`, each furnished as
/// the descriptor `find_descriptor` gives its provider names, and the writer it shares, for the
/// account tests here and in the crates above.
#[cfg(any(test, feature = "test-support"))]
pub async fn open_test_registry(
    database: &sidekicks_store::database::writer::test_file::TestDatabase,
    data_folder: &std::path::Path,
    find_descriptor: ProviderDescriptorLookup,
) -> (ProviderAccountRegistry, Arc<DatabaseWriter>) {
    let writer = Arc::new(
        DatabaseWriter::open(
            database.opener(),
            sidekicks_store::database::writer::DatabaseWriterOptions::default(),
        )
        .await
        .expect("the writer opens its database"),
    );
    let reads = DatabaseReadPool::new(
        database.path(),
        PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY,
    );
    let registry = ProviderAccountRegistry::new(
        Arc::new(reads),
        Arc::clone(&writer),
        data_folder.to_owned(),
        find_descriptor,
    );
    (registry, writer)
}

#[cfg(test)]
pub(crate) mod tests;

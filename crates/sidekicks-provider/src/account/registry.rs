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
//!   moves the generation. A confirmed or unanswered logout raises the generation and
//!   stores the login as gone or uncertain respectively.
//! - An account's place on the limits read's throttle ladder is kept on its row, so a restart
//!   resumes a hold where it stood.
//! - The limit resets an account can redeem are kept from its last limits read, none where that
//!   read carried no count.
//! - Import receipts belong to the provider and the selected note folders.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::types::{Type, Value};
use rusqlite::{ErrorCode, OptionalExtension};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::provider::account::record::{
    BillingMode, CredentialGeneration, DisplayLabel, PROVIDER_ACCOUNT_DISPLAY_LABEL_MAX_LEN,
    ProviderAccountHealthState, ProviderAccountId, ProviderAccountMemoryImportOutcome,
    ProviderAuthMode,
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
use sidekicks_store::database::stored_column::{returned_text, text_column};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_workspace::project::records::{AttachedProjectRoot, read_roots_on};

pub use self::distribution::HomePlacements;
use self::record::{
    ACCOUNT_HEALTH_SQL, query_accounts, query_registered_account, read_written_account,
};
use self::tokens::SealedTokens;
use crate::account::credential_home::marks::{ACCOUNT_ID_BYTES, MarkedHome, clear_minted_mark};
use crate::account::credential_home::{
    ACCOUNT_SIGN_OUT_BOUND, CredentialHome, CredentialHomeIdentity, create_credential_home,
    remove_unadmitted_home,
};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::memory_import::MemoryImportError;
use crate::account::observed_auth_modes::ObservedAuthModes;
use crate::account::resolver::{credential_guard, current_account_guard, registered_account_guard};
use crate::account::sign_in::ProviderAccountNotificationPublisher;
use crate::account::usage_turns::credential_generation_binding;
use crate::driver::contract::account::{ObservedAccountIdentity, ProviderAccountLegs};
use crate::driver::{ProviderDescriptor, ProviderDescriptorLookup};
use crate::wsl::{GuestHome, prepare_home};

mod distribution;
mod health;
pub mod publication;
pub mod quota;
pub(crate) mod read_hold;
pub mod record;
pub mod removal;
pub(super) mod tokens;

/// The registry reads all accounts, a provider's accounts, one account, removal intents,
/// waiting workflow runs, display label use and sealed token authorization.
/// The observer reads stored quotas, the read hold, resets and the last window-start turn.
/// Automatic selections compare a snapshot of the participating accounts.
pub const PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY: usize = 12;

// The provider's first account becomes its current one; a later one leaves the mark where it is.
static INSERT_ACCOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO provider_accounts (account_id, provider, display_label, display_label_folded,
                                       credential_home_path, credential_home_identity,
                                       billing_mode, is_default,
                                       health_state, health_observed_at, known_health_state,
                                       observed_auth_mode, created_at, updated_at)
  SELECT @account_id, @provider, @display_label, @display_label_folded, @credential_home_path,
         @credential_home_identity, @billing_mode,
         NOT EXISTS (SELECT 1 FROM provider_accounts WHERE provider = @provider AND is_default = 1),
         @health_state, @health_observed_at, {KNOWN_HEALTH_STATE_SQL}, @observed_auth_mode,
         {DATABASE_NOW_SQL}, {DATABASE_NOW_SQL}"
    )
});

// A background read already underway can still report a lost sign-in during the folder check.
// A target held by sign-in or reset defers this check until the hold ends.
static SIGN_IN_GONE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM provider_accounts
          WHERE account_id = @account_id AND {ACCOUNT_HEALTH_SQL} = @refused_health"
    )
});

// A removal can hand the mark to another account while a switch prepares its moves.
// Return the id of the account that actually lost the mark.
static CLEAR_CURRENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET is_default = 0, updated_at = {DATABASE_NOW_SQL}
   WHERE is_default = 1
     AND account_id != @account_id
     AND provider = @provider
  RETURNING account_id"
    )
});

static SET_CURRENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET is_default = 1, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0 AND is_default = 0"
    )
});

// The state a reading leaves as the last one that told: its own, unless it could not tell.
const KNOWN_HEALTH_STATE_SQL: &str =
    "CASE WHEN @health_state IS @indeterminate THEN NULL ELSE @health_state END";

static RECORD_RESET_CREDITS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET reset_credits_available = @reset_credits_available, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND credential_generation = @generation AND removal_intent = 0"
    )
});

const RECORD_MEMORY_IMPORT_SQL: &str = "INSERT INTO provider_memory_imports
    (provider, completed, outcome)
    SELECT provider, @completed, @outcome FROM provider_accounts
     WHERE account_id = @account_id AND removal_intent = 0
    ON CONFLICT(provider) DO UPDATE SET
      completed = excluded.completed, outcome = excluded.outcome";

// Whether another account of the provider holds the folded name, as the unique name compares it.
const DISPLAY_LABEL_HELD_SQL: &str = "SELECT EXISTS (SELECT 1 FROM provider_accounts \
     WHERE provider = ?1 AND display_label_folded = ?2 AND account_id != ?3)";

static CHANGE_SETTINGS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET display_label = COALESCE(@display_label, display_label),
         display_label_folded = COALESCE(@display_label_folded, display_label_folded),
         billing_mode = COALESCE(@billing_mode, billing_mode),
         updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0"
    )
});

/// A new account's id and credential home, held until the registry commits its row or
/// [`ProviderAccountRegistry::abandon`] removes the home.
#[derive(Debug)]
pub struct MintedAccount(MarkedHome);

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
    /// Reauthentication advances a signed-in account even when its name is unavailable.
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
}

/// The account now current and the account the same write cleared, if any.
#[derive(Debug)]
pub struct CurrentAccountMark {
    /// The target with its default mark.
    pub account: RegisteredAccount,
    /// The previous default with its mark cleared.
    pub left: Option<RegisteredAccount>,
    /// False when the target already held the mark.
    pub is_moved: bool,
}

/// The name the person typed for an account added from a pasted token or API key.
pub type StoredDisplayLabel = FreeFormText<PROVIDER_ACCOUNT_DISPLAY_LABEL_MAX_LEN>;

/// One registered account as the registry stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredAccount {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// Its provider.
    pub provider: ProviderId,
    /// Its credential home.
    pub credential_home: CredentialHome,
    /// Distributions with a local configuration folder, in order of first use.
    pub distribution_homes: HomePlacements,
    /// Its credential generation.
    pub credential_generation: CredentialGeneration,
    /// How it is charged.
    pub billing_mode: BillingMode,
    /// Whether it is its provider's current account.
    pub is_default: bool,
    /// Its last stored observation, `None` until one is made.
    pub health: Option<HealthObservation>,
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
    /// The most recent whole-account reading. Sparse updates never advance this.
    pub limits_read_at: Option<WireInstant>,
    /// The paid token check reserved before handoff, until confirmed or withdrawn.
    pub(super) token_check_pending_at: Option<WireInstant>,
    /// A confirmed paid check, independent of the complete limits read.
    pub(super) token_check_read_at: Option<WireInstant>,
    /// The number of available usage resets known on this sign-in.
    pub reset_credits_available: Option<u32>,
    /// The provider's latest memory import, `None` until it has run.
    pub memory_import: Option<ProviderAccountMemoryImportOutcome>,
}

/// The registry of provider accounts, over the daemon's read connections and its one writer; it
/// holds no write handle of its own.
pub struct ProviderAccountRegistry {
    pub(super) reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    data_folder: PathBuf,
    observed_auth_modes: Arc<ObservedAuthModes>,
    pub(super) sealed_tokens: Arc<SealedTokens>,
    pub(super) find_descriptor: ProviderDescriptorLookup,
    publisher: Option<Arc<dyn ProviderAccountNotificationPublisher>>,
    publications: tokio::sync::Mutex<publication::Choices>,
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
            sealed_tokens: Arc::new(SealedTokens::new(Arc::clone(&reads))),
            reads,
            writer,
            data_folder,
            observed_auth_modes: Arc::default(),
            find_descriptor,
            publisher: None,
            publications: tokio::sync::Mutex::default(),
        }
    }

    /// Publishes distribution homes and signals when a committed change requires a fresh list.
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
            create_credential_home(&data_folder, descriptor, &account_id, &provider, None)
                .map(MintedAccount)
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
        self.read(minted.account_id().clone()).await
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
        let home_path = minted.home().path().to_str().ok_or_else(|| {
            ProviderAccountRegistryError::CredentialHome(std::io::ErrorKind::InvalidData.into())
        })?;
        let identity = minted
            .home()
            .identity()
            .and_then(CredentialHomeIdentity::to_stored)
            .map_err(ProviderAccountRegistryError::CredentialHome)?;
        let display_label = admission.display_label.as_ref().map(DisplayLabel::as_str);
        let display_label_folded = display_label.map(fold_name);
        let mut statements = vec![WriteStatement {
            sql: Cow::Borrowed(INSERT_ACCOUNT_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", minted.account_id().as_str()),
                text_binding("@provider", minted.provider().as_str()),
                nullable_text_binding("@display_label", display_label),
                nullable_text_binding("@display_label_folded", display_label_folded.as_deref()),
                text_binding("@credential_home_path", home_path),
                text_binding("@credential_home_identity", &identity),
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
        minted.check(self).await?;
        self.writer
            .write(statements)
            .await
            .map_err(label_refusal_or_failure)?;
        // The row names the home now, so a start's sweep keeps it with its mark or without.
        let data_folder = self.data_folder.clone();
        let record = minted.0.clone();
        if let Err(error) =
            run_on_blocking_thread(move || clear_minted_mark(&data_folder, &record)).await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "an admitted account's home kept its minted mark; the next start clears it"
            );
        }
        Ok(())
    }

    /// Prepares and records each installed copy's home before importing notes, even where no
    /// session has run yet. Fails if any home is unreachable.
    pub(super) async fn memory_import_homes(
        &self,
        spawner: &Spawner,
        account: &RegisteredAccount,
        descriptor: &'static ProviderDescriptor,
    ) -> Result<Vec<Option<Arc<GuestHome>>>, MemoryImportError> {
        let places = crate::installation::import_places(spawner, &self.reads, &account.provider)
            .await
            .map_err(std::io::Error::other)?;
        if places.is_empty() {
            // A missing installation must not consume an import attempt.
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "No installation was available to read the provider's memory.",
            )
            .into());
        }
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
                    .await
                    .map_err(ProviderAccountRegistryError::CredentialHome)?,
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
        let descriptor = self.provider_descriptor(minted.provider());
        let home = minted.0;
        let data = self.data_folder.clone();
        let Some(home) =
            remove_unadmitted_home(&data, home, descriptor, legs, ACCOUNT_SIGN_OUT_BOUND).await
        else {
            return Ok(());
        };
        run_on_blocking_thread(move || clear_minted_mark(&data, &home))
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

    /// Move `provider`'s default and read both changed accounts within the same write. A missing
    /// target, a competing mark or an unreadable row rolls back the whole change. A lost
    /// sign-in leaves the mark untouched and returns `None` unless the switch defers that check.
    /// An automatic choice must still have its original payer and both authenticated logins.
    pub async fn make_current(
        &self,
        account_id: &ProviderAccountId,
        provider: &ProviderId,
        defers_login_check: bool,
        automatic: Option<(&RegisteredAccount, CredentialGeneration, quota::QuotaGuard)>,
    ) -> Result<Option<CurrentAccountMark>, ProviderAccountRegistryError> {
        let id = text_binding("@account_id", account_id.as_str());
        let refused = (!defers_login_check).then_some(<&'static str>::from(
            ProviderAccountHealthState::ReauthRequired,
        ));
        let mut statements = Vec::new();
        if let Some((from, generation, guard)) = automatic {
            statements.extend([
                guard.statement(),
                current_account_guard(&from.account_id, provider),
                credential_guard(&from.account_id, from.credential_generation, true),
                credential_guard(account_id, generation, true),
            ]);
        }
        let offset = statements.len();
        statements.extend([
            registered_account_guard(account_id, provider),
            WriteStatement {
                sql: Cow::Borrowed(SIGN_IN_GONE_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    id.clone(),
                    nullable_text_binding("@refused_health", refused),
                ]),
                expected_row_count: Some(0),
            },
            WriteStatement {
                sql: Cow::Borrowed(CLEAR_CURRENT_SQL.as_str()),
                bindings: StatementBindings::Named(vec![
                    id.clone(),
                    text_binding("@provider", provider.as_str()),
                ]),
                expected_row_count: None,
            },
            WriteStatement {
                sql: Cow::Borrowed(SET_CURRENT_SQL.as_str()),
                bindings: StatementBindings::Named(vec![id]),
                expected_row_count: None,
            },
        ]);
        let target = account_id.clone();
        let placed = self
            .writer
            .write_and_read(statements, None, move |reader, results| {
                let left = results[offset + 2]
                    .rows
                    .first()
                    .map(|row| read_written_account(&reader, returned_text(row, 0)?))
                    .transpose()?;
                Ok(CurrentAccountMark {
                    account: read_written_account(&reader, target.as_str())?,
                    left,
                    is_moved: results[offset + 3].row_count == 1,
                })
            })
            .await;
        match placed {
            Err(error)
                if error
                    .refused_statement_index()
                    .is_some_and(|index| index < offset || index == offset + 1) =>
            {
                Ok(None)
            }
            other => other.map(Some).map_err(current_refusal_or_failure),
        }
    }

    /// Store the available reset count, or none if the provider omitted it.
    /// A removed account or a replaced generation returns `NotFound`.
    pub async fn record_reset_credits(
        &self,
        account: &RegisteredAccount,
        available: Option<u32>,
    ) -> Result<(), ProviderAccountRegistryError> {
        self.write(vec![WriteStatement {
            sql: Cow::Borrowed(RECORD_RESET_CREDITS_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", account.account_id.as_str()),
                credential_generation_binding("@generation", account.credential_generation),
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

    /// Read the attached workspaces and completed note scopes at one point in the import.
    /// Fail if either registration cannot be read.
    pub(super) async fn import_scopes(
        &self,
        provider: ProviderId,
    ) -> Result<(BTreeSet<String>, Vec<AttachedProjectRoot>), ProviderAccountRegistryError> {
        self.reads
            .read(ReadLength::Short, move |connection| {
                let completed = connection
                    .query_row(
                        "SELECT completed FROM provider_memory_imports WHERE provider = ?1",
                        [provider.as_str()],
                        |row| text_column(row, 0, |text| serde_json::from_str(&text)),
                    )
                    .optional()?
                    .unwrap_or_default();
                Ok((completed, read_roots_on(connection, None)?))
            })
            .await
    }

    /// Keep the completed scope keys and their visible outcome together. Fails on removal or
    /// when the database rejects the write.
    pub(super) async fn record_memory_import(
        &self,
        account_id: &ProviderAccountId,
        completed: &BTreeSet<String>,
        outcome: &ProviderAccountMemoryImportOutcome,
    ) -> Result<(), ProviderAccountRegistryError> {
        let completed = serde_json::to_string(completed).expect("scope digests serialize");
        let outcome = serde_json::to_string(outcome).expect("import outcomes serialize");
        self.write(vec![WriteStatement {
            sql: Cow::Borrowed(RECORD_MEMORY_IMPORT_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@account_id", account_id.as_str()),
                text_binding("@completed", &completed),
                text_binding("@outcome", &outcome),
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
        self.writer
            .write_and_read(
                vec![settings_statement(&account_id, &change)],
                None,
                move |reader, _| read_written_account(&reader, account_id.as_str()),
            )
            .await
            .map_err(label_refusal_or_failure)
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
    /// Verify the original home and its mark before provider use or admission.
    pub(super) async fn check(
        &self,
        registry: &ProviderAccountRegistry,
    ) -> Result<(), ProviderAccountRegistryError> {
        let data = registry.data_folder.clone();
        let descriptor = registry.provider_descriptor(self.provider());
        let home = self.0.clone();
        run_on_blocking_thread(move || {
            home.check_minted(&data, descriptor)?
                .map(drop)
                .ok_or_else(|| std::io::ErrorKind::NotFound.into())
        })
        .await
        .map_err(ProviderAccountRegistryError::from)
    }

    /// The account's minted id.
    pub fn account_id(&self) -> &ProviderAccountId {
        &self.0.account_id
    }

    /// The provider the account signs in to.
    pub fn provider(&self) -> &ProviderId {
        &self.0.provider
    }

    /// The home its sign-in runs in.
    pub fn home(&self) -> &CredentialHome {
        &self.0.home
    }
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

fn settings_statement(
    account_id: &ProviderAccountId,
    change: &AccountSettingsChange,
) -> WriteStatement {
    let display_label = change.display_label.as_ref().map(DisplayLabel::as_str);
    let display_label_folded = display_label.map(fold_name);
    WriteStatement {
        sql: Cow::Borrowed(CHANGE_SETTINGS_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@account_id", account_id.as_str()),
            nullable_text_binding("@display_label", display_label),
            nullable_text_binding("@display_label_folded", display_label_folded.as_deref()),
            nullable_text_binding(
                "@billing_mode",
                change.billing_mode.map(<&'static str>::from),
            ),
        ]),
        expected_row_count: Some(1),
    }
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

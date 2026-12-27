//! The one account resolver: a provider's current account, read alike for a new session's lead
//! and for a run's admission, with the guard that holds a session's first write to it, and the
//! daemon's accounts reader, which resolves an account's folders before any process starts on it.
//!
//! - A row marked for removal is never current and never resolves; the write that marks it makes
//!   the provider's first account left current, so a provider with accounts always has one.
//! - An account's folders resolve only for a registered account whose home is there; no sign-in
//!   check runs, so a run on an account whose login has gone starts and meets the provider's own
//!   refusal.
//! - A pasted token is read from the daemon's keychain, never from the account's home.

use std::borrow::Cow;
use std::error::Error;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, named_params};
use secrecy::SecretString;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::credential_store::SecretKeychain;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};

use crate::account::credential_home::CredentialHome;
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::observed_auth_modes::{ObservedAuthModeRead, ObservedAuthModes};
use crate::account::registry::record::{ACCOUNT_HEALTH_SQL, query_registered_account};
use crate::account::registry::tokens::SealedTokens;
use crate::account::registry::{
    PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY, ProviderAccountRegistry, RegisteredAccount,
};
use crate::driver::contract::ProviderDriver;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::ListModelsParams;
use crate::driver::{
    AccountFoldersError, CurrentProviderAccount, ProviderAccountFolders, ProviderAccountReader,
    ProviderDescriptor, ProviderDescriptorLookup,
};

/// The accounts reader shares the registry's registered account and sealed token queries.
/// The live pool also reads the current account and the list of account homes.
pub const PROVIDER_ACCOUNTS_STATEMENT_CAPACITY: usize =
    PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY + 2;

// The removal's marking write clears the mark, so a row marked for removal is never current.
const SELECT_CURRENT_ACCOUNT_SQL: &str = "SELECT account_id FROM provider_accounts
  WHERE provider = @provider AND is_default = 1";

// Holds only while the account the lead was resolved to is still its provider's current one.
const CURRENT_ACCOUNT_GUARD_SQL: &str = "SELECT 1 FROM provider_accounts
  WHERE account_id = @accountId AND provider = @provider AND is_default = 1";
const REGISTERED_ACCOUNT_GUARD_SQL: &str = "SELECT 1 FROM provider_accounts
  WHERE account_id = @accountId AND provider = @provider AND removal_intent = 0";

/// The daemon's accounts reader, over its read connections, its keychain service for provider
/// tokens, the registry's cache of each account's kind of sign-in and the lookup of each
/// provider's descriptor, which names an account's credential store.
pub struct ProviderAccounts {
    reads: Arc<DatabaseReadPool>,
    provider_tokens: Arc<dyn SecretKeychain>,
    observed_auth_modes: Arc<ObservedAuthModes>,
    sealed_tokens: Arc<SealedTokens>,
    find_descriptor: ProviderDescriptorLookup,
    data: PathBuf,
}

impl ProviderAccounts {
    /// Resolve an account using the same registry that admitted it. Its read pool
    /// includes [`PROVIDER_ACCOUNTS_STATEMENT_CAPACITY`] among the other readers.
    pub fn new(
        registry: &ProviderAccountRegistry,
        provider_tokens: Arc<dyn SecretKeychain>,
    ) -> Self {
        Self {
            reads: Arc::clone(&registry.reads),
            provider_tokens,
            observed_auth_modes: registry.observed_auth_modes(),
            sealed_tokens: Arc::clone(&registry.sealed_tokens),
            find_descriptor: Arc::clone(&registry.find_descriptor),
            data: registry.data_folder().to_path_buf(),
        }
    }
}

/// `provider`'s current account, or none registered, those marked for removal aside. Fails when
/// the read fails or the stored id is not an account id.
pub fn select_current_account(
    reader: &Connection,
    provider: &ProviderId,
) -> rusqlite::Result<CurrentProviderAccount> {
    Ok(reader
        .prepare_cached(SELECT_CURRENT_ACCOUNT_SQL)?
        .query_row(named_params! { "@provider": provider.as_str() }, |row| {
            text_column(row, 0, closed_word::<ProviderAccountId>)
                .map(CurrentProviderAccount::Current)
        })
        .optional()?
        .unwrap_or(CurrentProviderAccount::NoneRegistered))
}

/// Read a new session's catalog on the current login. A sign-out or credential change
/// during the read invalidates the result, even when the provider still lists models.
pub async fn read_current_models(
    pool: &DatabaseReadPool,
    provider: &ProviderId,
    driver: &dyn ProviderDriver,
) -> Result<Vec<ProviderModel>, DriverError> {
    let before = current_catalog_account(pool, provider).await?;
    let models = driver
        .list_models(ListModelsParams {
            independent_agent: None,
            session_id: None,
            provider_account_id: Some(before.account_id.clone()),
        })
        .await?;
    before.verify_catalog_account(pool).await?;
    Ok(models)
}

/// Resolve a provider's current account and its credential revision in one snapshot.
/// Fails when no current account is registered or the database cannot be read.
pub fn current_registered_account(
    snapshot: &Connection,
    provider: &ProviderId,
) -> Result<RegisteredAccount, DriverError> {
    let account = select_current_account(snapshot, provider)
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .into_required()?;
    registered_provider_account(snapshot, provider, &account)
}

/// Resolve a known payer without consulting the current account. Fails if the
/// account was removed, belongs to another provider or cannot be read.
pub fn registered_provider_account(
    snapshot: &Connection,
    provider: &ProviderId,
    account: &ProviderAccountId,
) -> Result<RegisteredAccount, DriverError> {
    query_registered_account(snapshot, account)
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .filter(|account| account.provider == *provider)
        .ok_or_else(|| {
            DomainError::new(
                "The provider account is not registered",
                RefusalCode::ProviderAccountNotRegistered,
            )
            .into()
        })
}

/// The login to use for a draft catalog or settings preview. Fails if the
/// current account has signed out, disappeared or cannot be read.
pub async fn current_catalog_account(
    pool: &DatabaseReadPool,
    provider: &ProviderId,
) -> Result<RegisteredAccount, DriverError> {
    let provider = provider.clone();
    let account = pool
        .read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            Ok::<_, ProviderAccountRegistryError>(current_registered_account(&snapshot, &provider))
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))??;
    check_sign_in(
        account.health.as_ref().map(|health| health.state),
        "Sign in again to list models.",
    )?;
    Ok(account)
}

impl RegisteredAccount {
    /// Refuse a draft reading if the current login changed while the driver was responding.
    pub async fn verify_catalog_account(&self, pool: &DatabaseReadPool) -> Result<(), DriverError> {
        let after = current_catalog_account(pool, &self.provider).await?;
        if self.account_id != after.account_id
            || self.credential_generation != after.credential_generation
        {
            return Err(settings_changed().into());
        }
        Ok(())
    }
}

/// Refuse a catalog or lead reading that no longer belongs to the selected settings.
pub fn settings_changed() -> DomainError {
    DomainError::new(
        "Session settings changed",
        RefusalCode::SessionChangeRefused,
    )
}

/// Refuse an operation on a signed-out account. An unknown reading is not a sign-out.
pub fn check_sign_in(
    health: Option<ProviderAccountHealthState>,
    message: &'static str,
) -> Result<(), DomainError> {
    if health == Some(ProviderAccountHealthState::ReauthRequired) {
        return Err(DomainError::new(
            message,
            RefusalCode::ProviderAccountNotAuthenticated,
        ));
    }
    Ok(())
}

/// Retains the selected credential through publication. An import can read defaults
/// without signing in. Granting Reviewed requires a settled authenticated account.
pub fn credential_guard(
    account: &ProviderAccountId,
    generation: CredentialGeneration,
    require_authenticated: bool,
) -> WriteStatement {
    let required = require_authenticated.then_some(ProviderAccountHealthState::Authenticated);
    guard_login(account, generation, required, None)
}

/// Keep a catalog or copy on its original login. An undecided health reading
/// permits the provider to answer, but a subsequent sign-out invalidates it.
pub fn active_credential_guard(
    account: &ProviderAccountId,
    generation: CredentialGeneration,
) -> WriteStatement {
    guard_login(
        account,
        generation,
        None,
        Some(ProviderAccountHealthState::ReauthRequired),
    )
}

fn guard_login(
    account: &ProviderAccountId,
    generation: CredentialGeneration,
    required: Option<ProviderAccountHealthState>,
    refused: Option<ProviderAccountHealthState>,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM provider_accounts WHERE account_id = @account
            AND credential_generation = @generation AND removal_intent = 0
            AND (@required IS NULL OR {ACCOUNT_HEALTH_SQL} = @required)
            AND (@refused IS NULL OR {ACCOUNT_HEALTH_SQL} IS NOT @refused)"
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@account", account.as_str()),
            crate::account::usage_turns::credential_generation_binding("@generation", generation),
            nullable_text_binding("@required", required.map(<&'static str>::from)),
            nullable_text_binding("@refused", refused.map(<&'static str>::from)),
        ]),
        expected_row_count: Some(1),
    }
}

/// The statement that refuses a write once `provider_account_id` is no longer `provider`'s
/// current account: it expects one row.
pub fn current_account_guard(
    provider_account_id: &ProviderAccountId,
    provider: &ProviderId,
) -> WriteStatement {
    account_guard(CURRENT_ACCOUNT_GUARD_SQL, provider_account_id, provider)
}

/// Refuses a write if the account a saved sidekick selected no longer belongs to this provider.
pub fn registered_account_guard(
    provider_account_id: &ProviderAccountId,
    provider: &ProviderId,
) -> WriteStatement {
    account_guard(REGISTERED_ACCOUNT_GUARD_SQL, provider_account_id, provider)
}

fn account_guard(
    sql: &'static str,
    provider_account_id: &ProviderAccountId,
    provider: &ProviderId,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![
            text_binding("@accountId", provider_account_id.as_str()),
            text_binding("@provider", provider.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The folders of the account whose home is `home` and whose provider `descriptor` describes: the
/// home is its configuration folder, and its credential store is the folder the descriptor names
/// under the home, the home itself where it names none or no descriptor is given. Looks at no
/// folder.
pub fn credential_home_folders(
    descriptor: Option<&ProviderDescriptor>,
    home: &CredentialHome,
) -> ProviderAccountFolders {
    let configuration_folder = home.path().to_path_buf();
    let store_components = descriptor.map_or(&[][..], |descriptor| {
        descriptor.account_home_credential_store_folder
    });
    let credential_store_folder = store_components
        .iter()
        .fold(configuration_folder.clone(), |path, part| path.join(part));
    ProviderAccountFolders {
        identity: home.1,
        configuration_folder,
        credential_store_folder,
    }
}

impl ProviderAccountReader for ProviderAccounts {
    // The folders of a registered account whose home stands; the folder is looked at on the
    // read's blocking thread.
    fn resolve_account_folders(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<ProviderAccountFolders, AccountFoldersError>> {
        let find_descriptor = Arc::clone(&self.find_descriptor);
        let data = self.data.clone();
        async move {
            self.reads
                .read(ReadLength::Short, move |connection| {
                    let account = query_registered_account(connection, &provider_account_id)
                        .map_err(|error| AccountFoldersError::Read(Box::new(error)))?
                        .ok_or(AccountFoldersError::NotFound)?;
                    let descriptor = find_descriptor(account.provider.as_str());
                    let home = &account.credential_home;
                    match home.verify(&data, &account.account_id, descriptor) {
                        Ok(true) => Ok(credential_home_folders(descriptor, home)),
                        Ok(false) => Err(AccountFoldersError::CredentialHomeUnavailable),
                        Err(error)
                            if matches!(
                                error.kind(),
                                ErrorKind::InvalidData
                                    | ErrorKind::NotFound
                                    | ErrorKind::NotADirectory
                            ) =>
                        {
                            Err(AccountFoldersError::CredentialHomeUnavailable)
                        }
                        Err(error) => Err(AccountFoldersError::Read(Box::new(error))),
                    }
                })
                .await
        }
        .boxed()
    }

    fn current_account(
        &self,
        provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CurrentProviderAccount, Box<dyn Error + Send + Sync>>> {
        async move {
            self.reads
                .read(ReadLength::Short, move |connection| {
                    select_current_account(connection, &provider_id).map_err(Into::into)
                })
                .await
        }
        .boxed()
    }

    fn read_credential_generation(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<CredentialGeneration, Box<dyn Error + Send + Sync>>> {
        async move {
            self.reads
                .read(ReadLength::Short, move |connection| {
                    query_registered_account(connection, &provider_account_id)?
                        .map(|account| account.credential_generation)
                        .ok_or_else(|| ProviderAccountRegistryError::NotFound.into())
                })
                .await
        }
        .boxed()
    }

    // Answers from the cache after an account's first read. A miss reads the row and stores it
    // only while no write dropped an entry since, else reads again; a failure is never stored.
    fn read_observed_auth_mode(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAuthMode>, Box<dyn Error + Send + Sync>>> {
        async move {
            loop {
                let seen_generation = match self.observed_auth_modes.read(&provider_account_id) {
                    ObservedAuthModeRead::Hit(mode) => return Ok(mode),
                    ObservedAuthModeRead::Miss { generation } => generation,
                };
                let read_account_id = provider_account_id.clone();
                let mode = self
                    .reads
                    .read(
                        ReadLength::Short,
                        move |connection| -> Result<_, Box<dyn Error + Send + Sync>> {
                            Ok(query_registered_account(connection, &read_account_id)?
                                .ok_or(ProviderAccountRegistryError::NotFound)?
                                .observed_auth_mode)
                        },
                    )
                    .await?;
                if self
                    .observed_auth_modes
                    .fill(provider_account_id.clone(), mode, seen_generation)
                {
                    return Ok(mode);
                }
            }
        }
        .boxed()
    }

    fn read_sealed_token(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<SecretString>, Box<dyn Error + Send + Sync>>> {
        async move {
            Ok(self
                .sealed_tokens
                .read(self.provider_tokens.as_ref(), &provider_account_id)
                .await?)
        }
        .boxed()
    }
}

impl From<DatabaseReadError> for AccountFoldersError {
    fn from(error: DatabaseReadError) -> Self {
        Self::Read(Box::new(error))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;
    use rusqlite::Connection;
    use sidekicks_contracts::provider::account::record::{
        ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
    };
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_store::credential_store::service::KeychainService;
    use sidekicks_store::credential_store::test_keychain::test_keychain;
    use sidekicks_store::database::writer::test_file::TestDatabase;

    use super::{ProviderAccounts, select_current_account};
    use crate::account::errors::is_account_not_found;
    use crate::account::registry::tests::{create_workflow_steps_table, register};
    use crate::account::registry::{
        AccountSettingsChange, HealthObservation, HealthObserver, ProviderAccountRegistry,
        open_test_registry,
    };
    use crate::driver::contract::account::ProviderSignInObservation;
    use crate::driver::schema::schema_parts;
    use crate::driver::stand_in_providers::stand_in_descriptor_of;
    use crate::driver::test_registry::{first_provider, second_provider};
    use crate::driver::{AccountFoldersError, ProviderAccountReader};

    fn accounts_over(registry: &ProviderAccountRegistry) -> (tempfile::TempDir, ProviderAccounts) {
        let (keychain_folder, _, keychain) = test_keychain(KeychainService::ProviderTokens);
        let accounts = ProviderAccounts::new(registry, keychain);
        (keychain_folder, accounts)
    }

    // Once a default is marked for removal, a session's create and a run's admission read the same
    // current account, and the marked account's folders do not resolve. Killed by the two reads
    // parting, and by the `removal_intent` filter dropped from the folders' read.
    #[tokio::test]
    async fn create_and_admission_read_one_current_account_and_a_marked_one_has_no_folders() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        let marked = register(&registry, first_provider()).await;
        register(&registry, first_provider()).await;
        assert!(marked.is_default, "the first account is current");
        create_workflow_steps_table(&database);
        registry
            .mark_removal_intent(&marked.account_id)
            .await
            .expect("the current account is marked for removal");
        let connection = Connection::open(database.path()).expect("the test opens the database");
        let (_keychain_folder, accounts) = accounts_over(&registry);

        let for_create = select_current_account(&connection, &first_provider())
            .expect("the current account is read");
        let for_admission = accounts
            .current_account(first_provider())
            .await
            .expect("the current account is read");
        assert_eq!(for_admission, for_create);
        assert!(matches!(
            accounts
                .resolve_account_folders(marked.account_id.clone())
                .await,
            Err(AccountFoldersError::NotFound)
        ));
    }

    // The reader is what every spawn context awaits before a process is built, so each refusal
    // here leaves no child process. An unregistered account refuses, a removed home refuses
    // though its stored reading is signed in, and a run resumed on it never falls back to the
    // current account; a present home resolves whatever its stored reading. Killed by the home
    // check dropped and by a sign-in check added.
    #[tokio::test]
    async fn folders_resolve_for_a_registered_account_with_its_home_whatever_its_sign_in() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        let current = register(&registry, first_provider()).await;
        let removed_home = register(&registry, first_provider()).await;
        registry
            .record_health(
                &current.account_id,
                &HealthObservation {
                    state: ProviderAccountHealthState::ReauthRequired,
                    observed_at: WireInstant::now(),
                },
                HealthObserver::Probe,
            )
            .await
            .expect("the signed-out reading is stored");
        std::fs::remove_dir_all(removed_home.credential_home.path()).expect("the home is removed");
        let stored = registry
            .read(removed_home.account_id.clone())
            .await
            .expect("the account is read");
        assert_eq!(
            stored.health.map(|health| health.state),
            Some(ProviderAccountHealthState::Authenticated)
        );
        let (_keychain_folder, accounts) = accounts_over(&registry);

        let unregistered = ProviderAccountId::new("0".repeat(32)).expect("an account id");
        assert!(matches!(
            accounts.resolve_account_folders(unregistered).await,
            Err(AccountFoldersError::NotFound)
        ));
        assert!(matches!(
            accounts
                .resolve_account_folders(removed_home.account_id.clone())
                .await,
            Err(AccountFoldersError::CredentialHomeUnavailable)
        ));
        let folders = accounts
            .resolve_account_folders(current.account_id.clone())
            .await
            .expect("a present home resolves signed out");
        assert_eq!(folders.configuration_folder, current.credential_home.path());
    }

    // An account's configuration folder is its home, and its credential store the folder its
    // provider names under the home: the first stand-in's store folder, the second's home itself.
    // Killed by the store folder read as the home, and by the first's store folder given to the
    // second.
    #[rstest]
    #[case::a_store_folder(first_provider(), &["store"])]
    #[case::the_home_itself(second_provider(), &[])]
    #[tokio::test]
    async fn an_accounts_credential_store_is_the_folder_its_provider_keeps_under_its_home(
        #[case] provider: ProviderId,
        #[case] store_components: &[&str],
    ) {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        let account = register(&registry, provider).await;
        let home = account.credential_home.path();

        let (_keychain_folder, accounts) = accounts_over(&registry);
        let folders = accounts
            .resolve_account_folders(account.account_id.clone())
            .await
            .expect("the account's folders resolve");

        assert_eq!(folders.configuration_folder, home);
        assert_eq!(
            folders.credential_store_folder,
            store_components
                .iter()
                .fold(home.to_path_buf(), |path, part| path.join(part))
        );
    }

    // Two runs on two accounts of one provider resolve their folders at once, each its own
    // account's, both folders under its own home and neither under the other's. Killed by one
    // account's folders reused for the other.
    #[tokio::test]
    async fn two_accounts_of_one_provider_resolved_at_once_each_answer_their_own_folders() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        let first = register(&registry, first_provider()).await;
        let second = register(&registry, first_provider()).await;
        let (_keychain_folder, accounts) = accounts_over(&registry);

        let (first_folders, second_folders) = tokio::join!(
            accounts.resolve_account_folders(first.account_id.clone()),
            accounts.resolve_account_folders(second.account_id.clone()),
        );

        for (account, other, folders) in [
            (&first, &second, first_folders),
            (&second, &first, second_folders),
        ] {
            let folders = folders.expect("each account's folders resolve");
            for folder in [
                &folders.configuration_folder,
                &folders.credential_store_folder,
            ] {
                assert!(folder.starts_with(account.credential_home.path()));
                assert!(!folder.starts_with(other.credential_home.path()));
            }
        }
    }

    #[tokio::test]
    async fn registry_changes_invalidate_the_cached_sign_in_mode() {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        let account = register(&registry, second_provider()).await;
        let (_keychain_folder, accounts) = accounts_over(&registry);
        let account_id = &account.account_id;
        assert_eq!(
            accounts
                .read_observed_auth_mode(account_id.clone())
                .await
                .expect("the kind is read"),
            None
        );

        create_workflow_steps_table(&database);
        let connection = Connection::open(database.path()).expect("the test opens the database");
        connection
            .execute(
                "UPDATE provider_accounts SET observed_auth_mode = ?1 WHERE account_id = ?2",
                [
                    <&'static str>::from(ProviderAuthMode::ApiKey),
                    account_id.as_str(),
                ],
            )
            .expect("the kind is changed past the registry");
        assert_eq!(
            accounts
                .read_observed_auth_mode(account_id.clone())
                .await
                .expect("the kind is read"),
            None,
            "a change made outside the registry does not change the cache"
        );

        let observation = HealthObservation {
            state: ProviderAccountHealthState::Authenticated,
            observed_at: WireInstant::now(),
        };
        registry
            .begin_token_replacement(account_id)
            .await
            .expect("the replacement is pending");
        registry
            .record_token_replacement(
                account_id,
                &AccountSettingsChange::default(),
                &observation,
                ProviderAuthMode::OauthToken,
            )
            .await
            .expect("the replaced token is stored");
        assert_eq!(
            accounts
                .read_observed_auth_mode(account_id.clone())
                .await
                .expect("the replacement is read"),
            Some(ProviderAuthMode::OauthToken)
        );

        let selected = registry
            .read(account_id.clone())
            .await
            .expect("the account reads after replacement");
        registry
            .record_sign_in(
                &selected,
                &WireInstant::now(),
                &ProviderSignInObservation::read_now(
                    Some(ProviderAuthMode::OauthSubscription),
                    true,
                ),
            )
            .await
            .expect("the sign-in is stored");
        assert_eq!(
            accounts
                .read_observed_auth_mode(account_id.clone())
                .await
                .expect("the sign-in is read"),
            Some(ProviderAuthMode::OauthSubscription)
        );

        registry
            .mark_removal_intent(account_id)
            .await
            .expect("the account is marked for removal");
        let error = accounts
            .read_observed_auth_mode(account_id.clone())
            .await
            .expect_err("a marked account is not registered");
        assert!(is_account_not_found(&*error), "{error}");
    }
}

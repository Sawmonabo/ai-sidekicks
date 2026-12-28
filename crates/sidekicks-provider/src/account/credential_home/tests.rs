use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::daemon::data::DataEraseAccountListing;
use sidekicks_contracts::provider::account::record::{
    BillingMode, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_platforms::{has_file_mode, real_path};
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::credential_store::test_keychain::test_keychain;
use sidekicks_store::data_folder::agent_memory_folder;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::writer::test_file::TestDatabase;

use super::marks::mark_removed;
use super::test_legs::RecordedSignOuts;
use super::{
    CredentialHomeCondition, CredentialHomeResetError, classify_credential_home,
    create_credential_home, reset_credential_home, sign_out_every_home,
};
use crate::account::home_lock::AccountHomeLock;
use crate::account::registry::tests::create_workflow_steps_table;
use crate::account::registry::{
    AccountAdmission, HealthObservation, HomePlacements,
    PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY, ProviderAccountRegistry, RegisteredAccount,
    open_test_registry,
};
use crate::account::resolver::credential_home_folders;
use crate::account::token_custody::ProviderTokenCustody;
use crate::account::token_custody::tests::snapshot;
use crate::driver::contract::MockProviderDriver;
use crate::driver::contract::account::ProviderAccountLegs;
use crate::driver::schema::schema_parts;
use crate::driver::stand_in_providers::{STAND_IN_PROVIDERS, stand_in_descriptor_of};
use crate::driver::test_registry::first_provider;
use crate::driver::{ProviderAccountFolders, ProviderDescriptorLookup};

// An account of the first stand-in provider, which keeps an agent-memory folder and a credential
// store folder in its home, admitted signed in.
async fn admit_signed_in(registry: &ProviderAccountRegistry) -> RegisteredAccount {
    let minted = registry
        .mint(first_provider())
        .await
        .expect("the account is minted");
    registry
        .admit(
            &minted,
            &AccountAdmission {
                display_label: None,
                billing_mode: BillingMode::Subscription,
                health: Some(HealthObservation {
                    state: ProviderAccountHealthState::Authenticated,
                    observed_at: WireInstant::now(),
                }),
                observed_auth_mode: None,
            },
        )
        .await
        .expect("the account is admitted")
}

// Signing out preserves the files a one-time memory import cannot restore.
#[tokio::test]
async fn signing_out_keeps_the_home_and_marks_the_same_account_signed_out() {
    let database = TestDatabase::new(schema_parts());
    let data_folder = tempfile::tempdir().expect("a data folder");
    let (registry, _writer) = open_test_registry(
        &database,
        data_folder.path(),
        Arc::new(stand_in_descriptor_of),
    )
    .await;
    let account = admit_signed_in(&registry).await;
    let home = account.credential_home.path();
    fs::create_dir_all(home.join("projects/a-project")).expect("a project folder is made");
    fs::write(home.join("projects/a-project/one.jsonl"), b"{}").expect("a transcript is kept");
    fs::write(home.join("projects/a-project/memory.md"), b"imported").expect("imported memory");
    fs::write(home.join("settings.json"), b"{}").expect("the settings are kept");
    fs::write(home.join("agent-memory/notes.md"), b"learned").expect("a memory is kept");
    let folders = ProviderAccountFolders {
        identity: Some(
            account
                .credential_home
                .identity()
                .expect("registered identity"),
        ),
        configuration_folder: home.to_owned(),
        credential_store_folder: home.join("store"),
    };
    let before = snapshot(home);
    let registry = Arc::new(registry);
    let (_keychain_folder, _, keychain) = test_keychain(KeychainService::ProviderTokens);
    let custody = ProviderTokenCustody::new(Arc::clone(&registry), keychain, HashMap::new());
    let home_lock = AccountHomeLock::default();
    let mut hanging = MockProviderDriver::new();
    hanging
        .expect_account_legs()
        .returning(|| Arc::new(RecordedSignOuts::hanging()));
    hanging
        .expect_forget_account()
        .times(1)
        .returning(|_, _| Box::pin(async { Ok(()) }));
    tokio::time::pause();
    let failure = reset_credential_home(
        &registry,
        &home_lock,
        &hanging,
        account.account_id.clone(),
        &custody,
        drop,
    )
    .await
    .expect_err("a logout that never answers times out");
    tokio::time::resume();
    assert!(matches!(failure, CredentialHomeResetError::Uncertain(_)));
    let uncertain = registry
        .read(account.account_id.clone())
        .await
        .expect("the account reads");
    assert_eq!(
        uncertain.credential_generation.get(),
        account.credential_generation.get() + 1
    );
    assert_eq!(
        uncertain.health.as_ref().map(|health| health.state),
        Some(ProviderAccountHealthState::Indeterminate)
    );
    assert_eq!(
        uncertain,
        RegisteredAccount {
            health: uncertain.health.clone(),
            credential_generation: uncertain.credential_generation,
            ..account.clone()
        }
    );

    let legs = Arc::new(RecordedSignOuts::default());
    let mut driver = MockProviderDriver::new();
    let recorded = Arc::clone(&legs);
    driver
        .expect_account_legs()
        .times(1)
        .return_once(move || recorded as Arc<dyn ProviderAccountLegs>);
    driver
        .expect_forget_account()
        .times(1)
        .returning(|_, _| Box::pin(async { Ok(()) }));

    let generation = reset_credential_home(
        &registry,
        &home_lock,
        &driver,
        account.account_id.clone(),
        &custody,
        drop,
    )
    .await
    .expect("the account signs out");

    assert_eq!(legs.signed_out(), [(account.account_id.clone(), folders)]);
    assert_eq!(snapshot(home), before);
    assert_eq!(
        fs::read(agent_memory_folder(data_folder.path()).join("notes.md"))
            .expect("the shared memory is kept"),
        b"learned"
    );
    let after = registry
        .read(account.account_id.clone())
        .await
        .expect("the account reads");
    assert_eq!(after.credential_generation, generation);
    assert_eq!(generation.get(), uncertain.credential_generation.get() + 1);
    let health = after.health.map(|health| health.state);
    assert_eq!(health, Some(ProviderAccountHealthState::ReauthRequired));
    assert_eq!(
        classify_credential_home(&after.credential_home, health).expect("the home is looked at"),
        CredentialHomeCondition::Husked
    );
}

// A home's `agent-memory`, where its provider keeps its agents' memory, is the daemon's one
// all-projects memory folder, and its credential store folder stands from the mint, readable by its
// owner alone. Killed by the link aimed at the person's own memory folder, or at none, or by a mint
// that leaves the store folder to the provider.
#[test]
fn a_home_s_agent_memory_resolves_to_the_all_projects_folder() {
    let data_folder = tempfile::tempdir().expect("a data folder");
    let account_id = ProviderAccountId::new("0123456789abcdef0123456789abcdef".to_owned())
        .expect("a test account id");

    let home = create_credential_home(
        data_folder.path(),
        Some(STAND_IN_PROVIDERS[0]),
        &account_id,
        &first_provider(),
        None,
    )
    .expect("the home is made")
    .home;

    assert_eq!(
        real_path(&home.path().join("agent-memory")).expect("the link resolves"),
        real_path(&agent_memory_folder(data_folder.path())).expect("the shared folder resolves")
    );
    let store = home.path().join("store");
    assert!(
        fs::metadata(&store)
            .expect("the store folder stands")
            .is_dir()
    );
    assert!(has_file_mode(&store, 0o700).expect("the store folder's mode reads"));
}

// Every home the erase deletes is signed out in its own folders before the homes go: a listed
// account's, one whose removal has begun, a removed account's kept home and one minted for a
// sign-in that did not finish, while a removed mark whose home is gone signs nothing out; each
// refused one is answered with its provider and how it stood on the list; a row whose provider is
// no provider id is answered as unnamed while the rest still sign out. Killed by a row
// mid-removal skipped, by the removed or the minted marks unread, by a gone home signed out, by
// the listing or the provider wrong, by a sign-out run in another account's folders, by the
// unnamed row not answered, and by an unnamed row failing the whole read.
#[tokio::test]
async fn every_home_the_erase_deletes_is_signed_out_and_a_refused_one_is_answered() {
    let database = TestDatabase::new(schema_parts());
    let data_folder = tempfile::tempdir().expect("a data folder");
    let (registry, writer) = open_test_registry(
        &database,
        data_folder.path(),
        Arc::new(stand_in_descriptor_of),
    )
    .await;
    create_workflow_steps_table(&database);
    let listed = admit_signed_in(&registry).await;
    let removing = admit_signed_in(&registry).await;
    registry
        .mark_removal_intent(&removing.account_id)
        .await
        .expect("the removal begins");
    let removed = admit_signed_in(&registry).await;
    registry
        .mark_removal_intent(&removed.account_id)
        .await
        .expect("the removal begins");
    registry
        .record_marked_removal(&removed.account_id)
        .await
        .expect("the home is retained")
        .delete()
        .await
        .expect("the row goes");
    let unfinished = registry
        .mint(first_provider())
        .await
        .expect("an account is minted");
    let gone = ProviderAccountId::new("f".repeat(32)).expect("a test account id");
    mark_removed(
        data_folder.path(),
        &gone,
        &first_provider(),
        Some(STAND_IN_PROVIDERS[0]),
        super::CredentialHome::at(super::home_path(data_folder.path(), &gone)),
        HomePlacements::default(),
    )
    .expect("a home with no folder is marked");
    writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
                   billing_mode, created_at, updated_at)
                 VALUES ('account-unnamed', 'Not A Provider', '/nowhere', 'unknown',
                   '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            ),
            bindings: StatementBindings::None,
            expected_row_count: Some(1),
        }])
        .await
        .expect("a damaged row is stored");
    let reads = DatabaseReadPool::new(
        database.path(),
        PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY,
    );
    let legs = Arc::new(RecordedSignOuts::refusing([
        removing.account_id.clone(),
        removed.account_id.clone(),
        unfinished.account_id().clone(),
    ]));

    let find_descriptor: ProviderDescriptorLookup = Arc::new(stand_in_descriptor_of);
    let answered = sign_out_every_home(
        &reads,
        data_folder.path(),
        &find_descriptor,
        &HashMap::from([(
            first_provider(),
            Arc::clone(&legs) as Arc<dyn ProviderAccountLegs>,
        )]),
        Duration::from_secs(5),
    )
    .await
    .expect("the homes read");

    assert!(answered.has_unnamed_home, "the damaged row is answered");
    let mut failed: Vec<_> = answered
        .failures
        .into_iter()
        .map(|left| (left.account_id, left.provider, left.listing))
        .collect();
    failed.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    let mut expected_failed = [
        (
            removing.account_id.clone(),
            DataEraseAccountListing::Removed,
        ),
        (removed.account_id.clone(), DataEraseAccountListing::Removed),
        (
            unfinished.account_id().clone(),
            DataEraseAccountListing::SignInUnfinished,
        ),
    ]
    .map(|(account_id, listing)| (account_id, first_provider(), listing));
    expected_failed.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    assert_eq!(failed, expected_failed);
    let mut signed_out = legs.signed_out();
    signed_out.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    let mut expected = [
        (listed.account_id, listed.credential_home),
        (removing.account_id, removing.credential_home),
        (removed.account_id, removed.credential_home),
        (unfinished.account_id().clone(), unfinished.home().clone()),
    ]
    .map(|(account_id, home)| {
        (
            account_id,
            credential_home_folders(Some(STAND_IN_PROVIDERS[0]), &home),
        )
    });
    expected.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    assert_eq!(signed_out, expected);
}

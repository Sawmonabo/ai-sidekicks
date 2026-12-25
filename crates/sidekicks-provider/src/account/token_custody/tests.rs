use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_contracts::provider::account::record::{
    BillingMode, ProviderAccountHealthState, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::account::sign_in::ProviderAccountCredentialSealRefusedDetails;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::SecretKeychain;
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::credential_store::test_keychain::{CountingKeychain, test_keychain};
use sidekicks_store::database::writer::test_file::TestDatabase;
use tokio::sync::Notify;

use super::{ProviderTokenCustody, TokenAccountRegistration, TokenCustodyError, read_sealed_token};
use crate::account::credential_home::reset_credential_home;
use crate::account::home_lock::AccountHomeLock;
use crate::account::registry::tests::create_workflow_steps_table;
use crate::account::registry::{
    AccountAdmission, MintedAccount, ProviderAccountRegistry, open_test_registry,
};
use crate::driver::ProviderAccountFolders;
use crate::driver::contract::MockProviderDriver;
use crate::driver::contract::account::ProviderTokenStatusLegs;
use crate::driver::contract::error::DriverError;
use crate::driver::schema::schema_parts;
use crate::driver::stand_in_providers::stand_in_descriptor_of;
use crate::driver::test_registry::first_provider;

// What the scripted status read answers.
#[derive(Clone, Copy)]
enum StatusAnswer {
    Accepts(ProviderAuthMode),
    Refuses,
    NeverAnswers,
}

// A re-supplied token as the hand saw it: the account, the token, what the keychain held for the
// account and the account's generation at that moment.
#[derive(Debug, PartialEq, Eq)]
struct SeenHand {
    account_id: ProviderAccountId,
    token: String,
    sealed: Option<String>,
    generation: u64,
}

// A provider's legs whose status read answers as the test sets and counts its calls, and whose
// hand of a re-supplied token records what it saw in `keychain` and `registry`, failing where the
// test sets it to.
struct ScriptedStatusLegs {
    answer: Mutex<StatusAnswer>,
    calls: Mutex<usize>,
    // Woken by a read that never answers, once it is reached.
    stalled: Notify,
    keychain: Arc<CountingKeychain>,
    registry: Arc<ProviderAccountRegistry>,
    hands: Mutex<Vec<SeenHand>>,
    is_hand_failing: Mutex<bool>,
}

struct Fixture {
    database: TestDatabase,
    data_folder: tempfile::TempDir,
    registry: Arc<ProviderAccountRegistry>,
    keychain: Arc<CountingKeychain>,
    status_legs: Arc<ScriptedStatusLegs>,
    custody: Arc<ProviderTokenCustody>,
    _keychain_folder: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let database = TestDatabase::new(schema_parts());
        let data_folder = tempfile::tempdir().expect("a data folder");
        let (registry, _writer) = open_test_registry(
            &database,
            data_folder.path(),
            Arc::new(stand_in_descriptor_of),
        )
        .await;
        create_workflow_steps_table(&database);
        let registry = Arc::new(registry);
        let (keychain_folder, _, keychain) = test_keychain(KeychainService::ProviderTokens);
        let keychain = Arc::new(CountingKeychain::new(keychain));
        let status_legs = Arc::new(ScriptedStatusLegs {
            answer: Mutex::new(StatusAnswer::Accepts(ProviderAuthMode::OauthToken)),
            calls: Mutex::new(0),
            stalled: Notify::new(),
            keychain: Arc::clone(&keychain),
            registry: Arc::clone(&registry),
            hands: Mutex::default(),
            is_hand_failing: Mutex::new(false),
        });
        let custody = Arc::new(ProviderTokenCustody::new(
            Arc::clone(&registry),
            Arc::clone(&keychain) as _,
            HashMap::from([(
                first_provider(),
                Arc::clone(&status_legs) as Arc<dyn ProviderTokenStatusLegs>,
            )]),
        ));
        Self {
            database,
            data_folder,
            registry,
            keychain,
            status_legs,
            custody,
            _keychain_folder: keychain_folder,
        }
    }

    fn answer(&self, answer: StatusAnswer) {
        *lock(&self.status_legs.answer) = answer;
    }

    async fn mint(&self) -> MintedAccount {
        self.registry
            .mint(first_provider())
            .await
            .expect("the account is minted")
    }

    // Registers a fresh account on `token`, the status read accepting it.
    async fn register(&self, name: &str, token: &str) -> ProviderAccountId {
        let minted = self.mint().await;
        self.custody
            .register(
                &minted,
                &folders(&minted),
                registration(name),
                &secret(token),
            )
            .await
            .expect("the token is registered");
        minted.account_id().clone()
    }

    async fn mark_removal_intent(&self, account_id: &ProviderAccountId) {
        self.registry
            .mark_removal_intent(account_id)
            .await
            .expect("the row is marked");
    }

    // Whether a row of `account_id` is stored, marked or not.
    async fn has_row(&self, account_id: &ProviderAccountId) -> bool {
        let accounts = self
            .registry
            .read_account_ids_by_removal_intent()
            .await
            .expect("the accounts read");
        accounts.registered.contains(account_id) || accounts.marked.contains(account_id)
    }
}

impl ProviderTokenStatusLegs for ScriptedStatusLegs {
    fn read_token_status<'call>(
        &'call self,
        _provider_account_id: &'call ProviderAccountId,
        _folders: &'call ProviderAccountFolders,
        _token: &'call SecretString,
    ) -> BoxFuture<'call, Result<Option<ProviderAuthMode>, DriverError>> {
        *lock(&self.calls) += 1;
        let answer = *lock(&self.answer);
        match answer {
            StatusAnswer::Accepts(mode) => async move { Ok(Some(mode)) }.boxed(),
            StatusAnswer::Refuses => async { Ok(None) }.boxed(),
            StatusAnswer::NeverAnswers => {
                self.stalled.notify_one();
                futures::future::pending().boxed()
            }
        }
    }

    fn hand_resupplied_token<'call>(
        &'call self,
        provider_account_id: &'call ProviderAccountId,
        _folders: &'call ProviderAccountFolders,
        token: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), DriverError>> {
        async move {
            let account = self
                .registry
                .read(provider_account_id.clone())
                .await
                .expect("the account is registered");
            let sealed = sealed_value(self.keychain.inner(), provider_account_id).await;
            lock(&self.hands).push(SeenHand {
                account_id: provider_account_id.clone(),
                token: token.expose_secret().to_owned(),
                sealed,
                generation: account.credential_generation.get(),
            });
            if *lock(&self.is_hand_failing) {
                return Err(DriverError::Internal("the test fails the hand".into()));
            }
            Ok(())
        }
        .boxed()
    }
}

async fn sealed_value(
    keychain: &dyn SecretKeychain,
    account_id: &ProviderAccountId,
) -> Option<String> {
    read_sealed_token(keychain, account_id)
        .await
        .expect("the sealed token reads")
        .map(|value| value.expose_secret().to_owned())
}

fn secret(text: &str) -> SecretString {
    SecretString::from(text)
}

fn registration(name: &str) -> TokenAccountRegistration {
    TokenAccountRegistration {
        display_label: serde_json::from_value(name.into()).expect("a test name"),
        billing_mode: BillingMode::Subscription,
    }
}

fn folders(minted: &MintedAccount) -> ProviderAccountFolders {
    let home = minted.home().path().to_owned();
    ProviderAccountFolders {
        configuration_folder: home.clone(),
        credential_store_folder: home,
    }
}

/// Every file and folder under `root`, each file with its bytes.
pub(crate) fn snapshot(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("the folder reads") {
            let path = entry.expect("the entry reads").path();
            let name = path
                .strip_prefix(root)
                .expect("under the root")
                .to_string_lossy()
                .into();
            if path.is_dir() {
                entries.insert(name, None);
                folders.push(path);
            } else {
                entries.insert(name, Some(std::fs::read(&path).expect("the file reads")));
            }
        }
    }
    entries
}

// A registration interrupted after its seal leaves an unregistered item. The sweep removes
// that item and finishes marked removals on either side of item destruction.
#[tokio::test]
async fn the_start_sweep_finishes_every_crash_point() {
    let fixture = Fixture::new().await;
    let kept = fixture.register("Kept", "kept-token").await;
    let mut abandoned = Vec::new();

    for (label, has_item) in [("Pending removal", true), ("Token removed", false)] {
        let minted = fixture.mint().await;
        let account_id = minted.account_id().clone();
        fixture
            .custody
            .register(
                &minted,
                &folders(&minted),
                registration(label),
                &secret("t"),
            )
            .await
            .expect("the token is registered");
        fixture.mark_removal_intent(&account_id).await;
        if !has_item {
            assert!(
                fixture
                    .keychain
                    .remove(account_id.as_str())
                    .await
                    .expect("the stranded token is removed")
            );
        }
        abandoned.push((account_id, minted.home().path().to_owned()));
    }

    let minted = fixture.mint().await;
    let account_id = minted.account_id().clone();
    abandoned.push((account_id.clone(), minted.home().path().to_owned()));
    fixture.answer(StatusAnswer::NeverAnswers);
    let custody = Arc::clone(&fixture.custody);
    let registration_task = tokio::spawn(async move {
        custody
            .register(
                &minted,
                &folders(&minted),
                registration("Stopped"),
                &secret("t"),
            )
            .await
    });
    fixture.status_legs.stalled.notified().await;
    registration_task.abort();
    assert!(
        registration_task
            .await
            .is_err_and(|ended| ended.is_cancelled())
    );
    assert!(!fixture.has_row(&account_id).await);
    assert_eq!(
        sealed_value(fixture.keychain.inner(), &account_id)
            .await
            .as_deref(),
        Some("t")
    );

    let abandoned: Vec<_> = abandoned
        .into_iter()
        .map(|(account, home)| {
            let before = snapshot(&home);
            (account, home, before)
        })
        .collect();
    fixture.custody.sweep().await.expect("the sweep runs");

    for (account, home, before) in abandoned {
        assert!(!fixture.has_row(&account).await);
        assert_eq!(snapshot(&home), before, "the home stays on disk as it was");
    }
    assert_eq!(
        fixture
            .keychain
            .accounts()
            .await
            .expect("the keychain lists its accounts"),
        [kept.as_str()]
    );
    assert_eq!(
        sealed_value(fixture.keychain.inner(), &kept)
            .await
            .as_deref(),
        Some("kept-token")
    );
    fixture
        .registry
        .read(kept)
        .await
        .expect("the registered account stays");
}

/// A locked and an unavailable keychain each refuse the registration with
/// `provider.account.credentialSealRefused` and their own cause, before any status read, and no
/// file under the data folder changes and no row is written. Fails when a refused seal falls back
/// to a write anywhere else, and when the cause is not carried.
#[rstest]
#[case::locked(KeychainRefusalCause::Locked)]
#[case::unavailable(KeychainRefusalCause::Unavailable)]
#[tokio::test]
async fn a_refused_seal_answers_its_cause_and_writes_nothing(#[case] cause: KeychainRefusalCause) {
    let fixture = Fixture::new().await;
    let minted = fixture.mint().await;
    let before = snapshot(fixture.data_folder.path());
    fixture.keychain.set_write_refusal(Some(cause));

    let refused = fixture
        .custody
        .register(
            &minted,
            &folders(&minted),
            registration("Sealed"),
            &secret("token"),
        )
        .await
        .expect_err("a token the keychain refuses is not registered");

    assert!(matches!(refused, TokenCustodyError::Sealing(_)));
    let HandlerError::Refused(refusal) = HandlerError::from(refused) else {
        panic!("a seal refusal answers a refusal");
    };
    assert_eq!(
        refusal.code,
        RefusalCode::ProviderAccountCredentialSealRefused
    );
    assert_eq!(
        refusal
            .detail
            .map(|detail| serde_json::Value::Object(*detail)),
        Some(
            serde_json::to_value(ProviderAccountCredentialSealRefusedDetails { cause })
                .expect("the details write")
        )
    );
    assert_eq!(snapshot(fixture.data_folder.path()), before);
    assert_eq!(
        fixture
            .keychain
            .accounts()
            .await
            .expect("the keychain lists its accounts"),
        [] as [String; 0]
    );
    assert!(!fixture.has_row(minted.account_id()).await);
    assert_eq!(*lock(&fixture.status_legs.calls), 0);
}

/// A re-supply naming an account that signs in another way is refused `provider.account.notFound`
/// before the provider reads the token: nothing is sealed and the account's generation and mode
/// stay. Fails when the re-supply seals the pasted token over the account's own sign-in.
#[tokio::test]
async fn a_resupply_of_an_account_that_signs_in_another_way_is_refused() {
    let fixture = Fixture::new().await;
    let minted = fixture.mint().await;
    let signed_in = fixture
        .registry
        .admit(
            &minted,
            &AccountAdmission {
                display_label: None,
                billing_mode: BillingMode::Subscription,
                health: None,
                observed_auth_mode: Some(ProviderAuthMode::OauthSubscription),
            },
        )
        .await
        .expect("the signed-in account is admitted");

    let home_lock = AccountHomeLock::default();
    let hold = home_lock.hold(signed_in.account_id.clone()).await;
    let refused = fixture
        .custody
        .replace(&hold, &secret("pasted"))
        .await
        .expect_err("a pasted token never replaces a sign-in");

    assert!(matches!(refused, TokenCustodyError::NotTokenAccount));
    let HandlerError::Refused(refusal) = HandlerError::from(refused) else {
        panic!("the re-supply answers a refusal");
    };
    assert_eq!(refusal.code, RefusalCode::ProviderAccountNotFound);
    assert_eq!(
        fixture
            .keychain
            .accounts()
            .await
            .expect("the keychain lists its accounts"),
        [] as [String; 0]
    );
    assert_eq!(*lock(&fixture.status_legs.calls), 0);
    let after = fixture
        .registry
        .read(signed_in.account_id)
        .await
        .expect("the account reads");
    assert_eq!(after.credential_generation, signed_in.credential_generation);
    assert_eq!(
        after.observed_auth_mode,
        Some(ProviderAuthMode::OauthSubscription)
    );
}

// A signed-out account has no sealed credential, but can be signed back in under the same id.
#[rstest]
#[case::token(ProviderAuthMode::OauthToken)]
#[case::key(ProviderAuthMode::ApiKey)]
#[tokio::test]
async fn signing_out_destroys_the_pasted_credential_and_allows_resupply(
    #[case] mode: ProviderAuthMode,
) {
    let fixture = Fixture::new().await;
    fixture.answer(StatusAnswer::Accepts(mode));
    let account_id = fixture.register("Pasted", "first").await;
    let home_lock = AccountHomeLock::default();
    let mut driver = MockProviderDriver::new();
    let forgotten = account_id.clone();
    driver
        .expect_forget_account()
        .withf(move |id| *id == forgotten)
        .times(1)
        .returning(|_| Box::pin(async { Ok(()) }));

    reset_credential_home(
        &fixture.registry,
        &home_lock,
        &driver,
        account_id.clone(),
        &fixture.custody,
    )
    .await
    .expect("the pasted credential is destroyed");
    assert!(
        sealed_value(fixture.keychain.inner(), &account_id)
            .await
            .is_none()
    );
    let account = fixture
        .registry
        .read(account_id.clone())
        .await
        .expect("the account stays registered");
    assert_eq!(account.credential_generation.get(), 2);
    assert_eq!(account.observed_auth_mode, Some(mode));
    assert_eq!(
        account
            .display_label
            .expect("the account keeps its name")
            .as_str(),
        "Pasted"
    );
    assert!(account.is_default);
    assert_eq!(
        account.health.map(|health| health.state),
        Some(ProviderAccountHealthState::ReauthRequired)
    );

    let hold = home_lock.hold(account_id.clone()).await;
    fixture
        .database
        .reader()
        .execute_batch(
            "CREATE TRIGGER refuse_replacement BEFORE UPDATE OF health_state ON provider_accounts
             BEGIN SELECT RAISE(ABORT, 'forced'); END",
        )
        .expect("the registry write is made to fail");
    let refused = fixture
        .custody
        .replace(&hold, &secret("refused"))
        .await
        .expect_err("a replacement has to commit its generation");
    assert!(matches!(refused, TokenCustodyError::Registry(_)));
    assert!(
        sealed_value(fixture.keychain.inner(), &account_id)
            .await
            .is_none()
    );
    fixture
        .database
        .reader()
        .execute_batch("DROP TRIGGER refuse_replacement")
        .expect("registry writes can resume");
    let replaced = fixture
        .custody
        .replace(&hold, &secret("again"))
        .await
        .expect("the signed-out account takes another token");
    assert_eq!(
        sealed_value(fixture.keychain.inner(), &account_id)
            .await
            .as_deref(),
        Some("again")
    );
    assert_eq!(replaced.credential_generation.get(), 3);
    assert_eq!(replaced.observed_auth_mode, Some(mode));
}

// A refused re-supply leaves the old token sealed and never hands a token to the running
// process. An accepted one is handed over after the seal and generation commit, even when the
// handover reports a failure. The account home stays byte-for-byte unchanged.
#[tokio::test]
async fn replace_hands_the_new_token_once_it_is_sealed() {
    let fixture = Fixture::new().await;
    let minted = fixture.mint().await;
    let home_before = snapshot(minted.home().path());
    fixture
        .custody
        .register(
            &minted,
            &folders(&minted),
            registration("Pasted"),
            &secret("first"),
        )
        .await
        .expect("the token is registered");
    let account = fixture
        .registry
        .read(minted.account_id().clone())
        .await
        .expect("the registered account reads");
    assert_eq!(
        account.observed_auth_mode,
        Some(ProviderAuthMode::OauthToken)
    );
    assert_eq!(
        account.health.map(|health| health.state),
        Some(ProviderAccountHealthState::Authenticated)
    );
    let account_id = account.account_id;
    let home_lock = AccountHomeLock::default();
    let hold = home_lock.hold(account_id.clone()).await;

    fixture.answer(StatusAnswer::Refuses);
    let refused = fixture
        .custody
        .replace(&hold, &secret("refused"))
        .await
        .expect_err("a token the provider refuses replaces nothing");
    assert!(matches!(refused, TokenCustodyError::NotAccepted));
    assert_eq!(*lock(&fixture.status_legs.hands), []);
    assert_eq!(
        sealed_value(fixture.keychain.inner(), &account_id)
            .await
            .as_deref(),
        Some("first")
    );

    fixture.answer(StatusAnswer::Accepts(ProviderAuthMode::OauthToken));
    fixture
        .custody
        .replace(&hold, &secret("second"))
        .await
        .expect("the token is replaced and handed");
    assert_eq!(
        *lock(&fixture.status_legs.hands),
        [SeenHand {
            account_id: account_id.clone(),
            token: "second".to_owned(),
            sealed: Some("second".to_owned()),
            generation: 2,
        }]
    );

    *lock(&fixture.status_legs.is_hand_failing) = true;
    let failed = fixture
        .custody
        .replace(&hold, &secret("third"))
        .await
        .expect_err("a hand that fails answers its failure");

    assert!(matches!(failed, TokenCustodyError::Handing(_)));
    assert!(matches!(
        HandlerError::from(failed),
        HandlerError::Internal(_)
    ));
    assert_eq!(
        sealed_value(fixture.keychain.inner(), &account_id)
            .await
            .as_deref(),
        Some("third")
    );
    assert_eq!(
        fixture
            .keychain
            .accounts()
            .await
            .expect("the keychain lists its accounts"),
        [account_id.as_str()]
    );
    assert_eq!(snapshot(minted.home().path()), home_before);
    let account = fixture
        .registry
        .read(account_id)
        .await
        .expect("the account stays");
    assert_eq!(account.credential_generation.get(), 3);
}

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::params;
use secrecy::SecretString;
use sidekicks_contracts::daemon::data::{
    DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME, DAEMON_LOCK_FILE_NAME, DaemonDataEraseResponse,
    DataEraseAccountFailure, DataEraseAccountListing, DataEraseSignOutFailure,
};
use sidekicks_contracts::daemon::secrets_place::{
    PlaceRecord, SECRETS_PLACE_RECORD_FILE_NAME, SecretsPlace,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::methods::ProviderSignOutOutcome;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{CredentialStore, read_volume, real_path, volume_user_folder_name};
use sidekicks_provider::account::credential_home::{
    HomeSignOutError, HomeSignOutFailure, HomesSignOut,
};
use sidekicks_provider::account::homes::AccountHomesReadError;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::test_registry::{first_provider, registry_of_first_provider};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::items::{SecretItems, SecretItemsStart, os_service_name};
use sidekicks_store::credential_store::os::TestStoreAccess;
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, open_database,
};
use tokio::sync::{Notify, watch};

use super::{
    DataErase, DataEraseDeps, DataEraseFailure, DataEraseOutcome, DataEraseRefusal, erase_data,
};
use crate::daemon::schema::schema_parts;

type CallLog = Arc<Mutex<Vec<String>>>;

// What the accounts' sign-out answers.
type SignOutAnswer = Result<HomesSignOut, AccountHomesReadError>;

// The erase runs in its order: the sign-ins under way end, then the provider accounts sign out in
// their homes while the folder and keychain are whole. The hosted revoke runs before the reply.
// The reply reports the unconfirmed sign-out and that a home row could not be named, so the list
// could not all be read; then the work stops while the data folder is whole, each
// provider's services end, the keychain's items go before the data folder closes, and the process
// ends last. Backups, worktrees and project folders survive. An
// account that does not sign out stops nothing. A second erase sent while the accounts sign out is
// refused and starts nothing. Killed by the sign-ins' end run after the sign-outs, after the answer
// or not at all, by the sign-out moved after the answer or after the work stops, by the account
// missing from the answer or answered without its provider, outcome or listing, by the
// unnamed row's flag dropped from the answer, by an erase
// that stops on that account, by a delete before the stop, by items deleted after the folder, by a
// provider service ended as for a restart, by a project folder or a backup deleted, by a second
// erase let run beside the first, and by a second erase answered as the first.
#[tokio::test]
async fn an_erase_runs_in_order_and_keeps_backups_and_project_folders() {
    let data_folder = tempfile::tempdir().expect("the data folder is made");
    let data = data_folder.path().join(".ai-sidekicks");
    let project = tempfile::tempdir().expect("the project folder is made");
    drop(make_database(&data));
    for kept in ["logs/service.log", "accounts/account-1/settings.json"] {
        write_file(&data.join(kept));
    }
    let backup = data
        .join("backups")
        .join("2026-10-20")
        .join("manifest.json");
    write_file(&backup);
    let preserved = [
        data.join("worktrees/sample/branch/uncommitted.rs"),
        data.join("projects/sample/main.rs"),
        data.join("other-project/src/new.rs"),
        data.join("other-backups/snapshot/manifest.json"),
    ];
    for path in &preserved {
        write_file(path);
    }
    let notice = data.join(DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME);
    fs::write(&notice, b"").expect("the previous erase awaits desktop cleanup");
    let repair_copy = data.join(format!("{DAEMON_DATABASE_FILE_NAME}.backup-read"));
    write_file(&repair_copy);
    let project_file = project.path().join("src").join("main.rs");
    write_file(&project_file);
    let credentials = CredentialStore::in_memory();
    let secret_service = os_service_name(&data, KeychainService::WorkflowSecrets);
    credentials
        .write(&secret_service, "deploy", &SecretString::from("planted"))
        .expect("an item is stored");
    let data_lock = DataFolderLock::take(&data).expect("the service holds the folder");
    let secret_items = SecretItems::new(SecretItemsStart {
        data_folder: data_lock.downgrade(),
        runs_while_logged_out: false,
        access: TestStoreAccess::new(credentials.clone()) as _,
        call_timeout: Duration::from_secs(5),
    })
    .expect("the system gives random bytes");

    let calls: CallLog = Arc::default();
    let mut driver = MockProviderDriver::new();
    let shutdown_calls = Arc::clone(&calls);
    driver
        .expect_shutdown()
        .times(1)
        .returning(move |intent, _deadline| {
            record(
                &shutdown_calls,
                format!("provider services end ({intent:?})"),
            );
            async {}.boxed()
        });
    let providers = Arc::new(registry_of_first_provider(Arc::new(driver)));
    let ended = Arc::new(Notify::new());
    let (stop_calls, sign_in_calls, sign_out_calls, close_calls, end_calls) = (
        Arc::clone(&calls),
        Arc::clone(&calls),
        Arc::clone(&calls),
        Arc::clone(&calls),
        Arc::clone(&calls),
    );
    let (stop_data, sign_in_data, sign_out_data) = (data.clone(), data.clone(), data.clone());
    let end_signal = Arc::clone(&ended);
    let (sign_out_credentials, sign_out_service) = (credentials.clone(), secret_service.clone());
    let revoke_calls = Arc::clone(&calls);
    let revoke_credentials = credentials.clone();
    let revoke_service = secret_service.clone();
    let sign_out_signal = Arc::new(Notify::new());
    let sign_out_started = Arc::clone(&sign_out_signal);
    // The sign-outs end only once the gate opens, so a second erase arrives while the first runs.
    let (gate, gate_open) = watch::channel(false);
    let root = data_lock.root().clone();
    let data_lock = Mutex::new(Some(data_lock));
    let erase = Arc::new(DataErase::new(DataEraseDeps {
        jobs: Default::default(),
        spawner: sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
            .expect("spawner"),
        data_folder: root,
        secret_items,
        providers,
        stop_work: Arc::new(move || {
            let whole = stop_data.join("daemon.db").exists();
            record(&stop_calls, format!("work stops (folder whole: {whole})"));
            let held = lock(&data_lock)
                .take()
                .expect("the service transfers its lock once");
            async move { Ok(held) }.boxed()
        }),
        end_sign_ins: Arc::new(move || {
            let whole = sign_in_data.join("accounts").exists();
            record(
                &sign_in_calls,
                format!("sign-ins end (folder whole: {whole})"),
            );
            async { Some(Box::new(|| {}) as Box<dyn FnOnce() + Send>) }.boxed()
        }),
        revoke_hosted_account: Arc::new(move || {
            let held = revoke_credentials
                .read(&revoke_service, "deploy")
                .expect("the store reads")
                .is_some();
            let calls = Arc::clone(&revoke_calls);
            Box::pin(async move {
                record(
                    &calls,
                    format!("hosted revoke attempted (item held: {held})"),
                );
            })
        }),
        sign_out_accounts: Arc::new(move || {
            let whole = sign_out_data.join("accounts").exists();
            let held = sign_out_credentials
                .read(&sign_out_service, "deploy")
                .expect("the store reads")
                .is_some();
            record(
                &sign_out_calls,
                format!("accounts sign out (folder whole: {whole}, item held: {held})"),
            );
            sign_out_started.notify_one();
            let mut gate_open = gate_open.clone();
            async move {
                gate_open
                    .wait_for(|is_open| *is_open)
                    .await
                    .expect("the gate stays while the test runs");
                Ok(HomesSignOut {
                    failures: vec![HomeSignOutFailure {
                        account_id: signed_in_account(),
                        provider: first_provider(),
                        listing: DataEraseAccountListing::Removed,
                        sign_out_outcome: ProviderSignOutOutcome::Uncertain,
                        cause: HomeSignOutError::Overran,
                    }],
                    has_unnamed_home: true,
                })
            }
            .boxed()
        }),
        close_data_folder: Arc::new(move || {
            let held = credentials
                .read(&secret_service, "deploy")
                .expect("the store reads")
                .is_some();
            record(&close_calls, format!("folder closes (item held: {held})"));
            async { Ok(()) }.boxed()
        }),
        end_process: Arc::new(move || {
            record(&end_calls, "process ends".to_owned());
            end_signal.notify_one();
        }),
    }));

    let first = tokio::spawn({
        let erase = Arc::clone(&erase);
        async move { erase.begin().await }
    });
    sign_out_signal.notified().await;
    assert!(
        notice.is_file(),
        "the previous erase must still be acknowledged"
    );
    assert!(matches!(
        erase.begin().await,
        Err(DataEraseFailure::Refused(DataEraseRefusal::Running))
    ));
    assert!(
        !first.is_finished(),
        "the erase answers once the sign-outs end"
    );
    assert_eq!(
        lock(&calls).len(),
        2,
        "nothing but the sign-ins' end and the sign-outs runs before the answer"
    );
    gate.send_replace(true);
    let answer = first
        .await
        .expect("the erase's call ends")
        .expect("the keychain can be emptied");
    assert_eq!(
        answer,
        DaemonDataEraseResponse {
            account_failures: vec![DataEraseAccountFailure {
                account_id: signed_in_account(),
                provider: first_provider(),
                listing: DataEraseAccountListing::Removed,
                sign_out_outcome: ProviderSignOutOutcome::Uncertain,
                cause: DataEraseSignOutFailure::TimedOut,
            }],
            is_account_list_unread: true,
            volume_folders_left: Vec::new(),
            is_volume_folder_list_unread: false,
        }
    );
    tokio::time::timeout(Duration::from_secs(10), ended.notified())
        .await
        .expect("the erase ends the process");

    assert_eq!(
        *lock(&calls),
        [
            "sign-ins end (folder whole: true)".to_owned(),
            "accounts sign out (folder whole: true, item held: true)".to_owned(),
            "hosted revoke attempted (item held: true)".to_owned(),
            "work stops (folder whole: true)".to_owned(),
            format!("provider services end ({:?})", DaemonStopIntent::Stop),
            "folder closes (item held: false)".to_owned(),
            "process ends".to_owned(),
        ]
    );
    for removed in ["logs", "accounts", DAEMON_DATABASE_FILE_NAME] {
        assert!(!data.join(removed).exists());
    }
    for path in &preserved {
        assert!(path.is_file(), "{} was lost", path.display());
    }
    assert!(data.join(DAEMON_LOCK_FILE_NAME).is_file());
    assert!(notice.is_file());
    assert!(!repair_copy.exists());
    DataFolderLock::take(&data).expect("the erase released the data folder");
    assert!(backup.is_file(), "an earlier backup keeps its copy");
    assert!(project_file.is_file(), "a project folder is untouched");
}

// An item the keychain refuses after the check passed keeps the secrets and the whole data folder,
// answered as kept, so the erase can run again. Killed by a refusal answered as erased, which the
// command line would print as everything erased, and by the service files deleted after a refusal.
#[tokio::test]
async fn a_refused_item_keeps_the_data_folder_and_is_answered_as_kept() {
    let data_folder = tempfile::tempdir().expect("the data folder is made");
    let data = data_folder.path().join(".ai-sidekicks");
    write_file(&data.join("daemon.db"));
    // The record names the operating system's store, so the erase must empty it.
    fs::write(
        data.join(SECRETS_PLACE_RECORD_FILE_NAME),
        serde_json::to_vec(&PlaceRecord::settled(SecretsPlace::OperatingSystem))
            .expect("the record encodes"),
    )
    .expect("the record is written");
    let credentials = CredentialStore::in_memory();
    let secret_service = os_service_name(&data, KeychainService::WorkflowSecrets);
    credentials
        .write(&secret_service, "deploy", &SecretString::from("planted"))
        .expect("an item is stored");
    let access = TestStoreAccess::new(credentials.clone());
    let data_lock = DataFolderLock::take(&data).expect("the service holds the folder");
    let secret_items = SecretItems::new(SecretItemsStart {
        data_folder: data_lock.downgrade(),
        runs_while_logged_out: false,
        access: access as _,
        call_timeout: Duration::from_secs(5),
    })
    .expect("the system gives random bytes");
    secret_items
        .check_for_erase()
        .await
        .expect("the keychain can be emptied");
    // The store stays open once the check opened it, so the refusal is the item's own.
    credentials.refuse_next_call(&secret_service, "deploy");

    let outcome = erase_data(
        &secret_items,
        data_lock,
        &sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current()).expect("spawner"),
        None,
        || async { Ok(()) }.boxed(),
    )
    .await;

    assert!(matches!(outcome, DataEraseOutcome::SecretsKept(_)));
    assert!(
        data.join("daemon.db").is_file(),
        "the data folder stays whole"
    );
}

// An erase that ends before it answers, here as its sign-out panics, fails with an error and lets
// the next erase start rather than refusing it as already running. Killed by the running flag left
// set on that path (the second erase is refused as running and never signs out).
#[tokio::test]
async fn an_erase_that_ends_before_it_answers_fails_and_admits_the_next() {
    let data_folder = tempfile::tempdir().expect("the data folder is made");
    let data = data_folder.path().join(".ai-sidekicks");
    fs::create_dir(&data).expect("the service folder is made");
    let data_lock = DataFolderLock::take(&data).expect("the service holds the folder");
    let secret_items = empty_secret_items(&data_lock);
    let sign_outs = Arc::new(Mutex::new(0_usize));
    let sign_out_count = Arc::clone(&sign_outs);
    let erase = Arc::new(DataErase::new(DataEraseDeps {
        jobs: Default::default(),
        spawner: sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
            .expect("spawner"),
        data_folder: data_lock.root().clone(),
        secret_items,
        providers: Arc::new(registry_of_first_provider(Arc::new(
            MockProviderDriver::new(),
        ))),
        revoke_hosted_account: Arc::new(|| Box::pin(async {})),
        sign_out_accounts: Arc::new(move || -> BoxFuture<'static, SignOutAnswer> {
            *lock(&sign_out_count) += 1;
            panic!("a provider's sign-out panics")
        }),
        end_sign_ins: Arc::new(|| {
            async { Some(Box::new(|| {}) as Box<dyn FnOnce() + Send>) }.boxed()
        }),
        stop_work: Arc::new(|| unreachable!("an erase that did not answer stops no work")),
        close_data_folder: Arc::new(|| unreachable!("an erase that did not answer closes nothing")),
        end_process: Arc::new(|| unreachable!("an erase that did not answer ends no process")),
    }));

    assert!(matches!(erase.begin().await, Err(DataEraseFailure::Ended)));
    assert!(matches!(erase.begin().await, Err(DataEraseFailure::Ended)));
    assert_eq!(
        *lock(&sign_outs),
        2,
        "the second erase starts and signs out"
    );
}

// Two sessions' folders on other volumes and a folder a purge owes go, each user folder with them,
// before the erase answers; a folder whose volume is not connected stays and is named in the
// answer. Killed by the sweep left out or moved after the answer, by the owed folders not read,
// and by a folder left unnamed.
#[tokio::test]
async fn an_erase_removes_every_sessions_other_volume_folder_and_names_each_left() {
    let root = tempfile::tempdir().expect("a scratch folder is made");
    let data = root.path().join(".ai-sidekicks");
    let connection = make_database(&data);
    let volumes = real_path(root.path()).expect("the scratch folder resolves");
    let user = volume_user_folder_name().expect("the volume folder has this user's name");
    let clone_name = mint_uuid_v7().to_string();
    let make_folder = |user_folder: &str| {
        let folder = volumes
            .join(user_folder)
            .join(&user)
            .join(mint_uuid_v7().to_string());
        write_file(&folder.join(&clone_name));
        folder
    };
    let (first, second, owed, absent) = (
        make_folder("user-a"),
        make_folder("user-a"),
        make_folder("user-b"),
        make_folder("user-c"),
    );
    let volume_id = read_volume(&volumes)
        .expect("the scratch volume reads")
        .id
        .to_string();
    let text = |folder: &Path| folder.to_str().expect("a test path is text").to_owned();
    for (folder, volume) in [
        (&first, volume_id.as_str()),
        (&second, volume_id.as_str()),
        (&absent, "absent-volume"),
    ] {
        connection
            .execute(
                "INSERT INTO checkpoint_volume_folders (session_id, folder, volume_id, folder_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    folder
                        .file_name()
                        .expect("a session's folder is named for it")
                        .to_str()
                        .expect("a session id is text"),
                    text(folder),
                    volume,
                    mint_uuid_v7().to_string()
                ],
            )
            .expect("the session's folder is recorded");
    }
    connection
        .execute(
            "INSERT INTO checkpoint_owed_folders (folder, volume_id, session_id, folder_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                text(&owed),
                volume_id,
                owed.file_name()
                    .and_then(|id| id.to_str())
                    .expect("the owner"),
                mint_uuid_v7().to_string()
            ],
        )
        .expect("the owed folder is recorded");
    drop(connection);
    let mut driver = MockProviderDriver::new();
    driver
        .expect_shutdown()
        .returning(|_intent, _deadline| async {}.boxed());
    let ended = Arc::new(Notify::new());
    let end_signal = Arc::clone(&ended);
    let data_lock = DataFolderLock::take(&data).expect("the service holds the folder");
    let secret_items = empty_secret_items(&data_lock);
    let root = data_lock.root().clone();
    let data_lock = Mutex::new(Some(data_lock));
    let erase = Arc::new(DataErase::new(DataEraseDeps {
        jobs: Default::default(),
        spawner: sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
            .expect("spawner"),
        data_folder: root,
        secret_items,
        providers: Arc::new(registry_of_first_provider(Arc::new(driver))),
        revoke_hosted_account: Arc::new(|| Box::pin(async {})),
        sign_out_accounts: Arc::new(|| {
            async {
                Ok(HomesSignOut {
                    failures: Vec::new(),
                    has_unnamed_home: false,
                })
            }
            .boxed()
        }),
        end_sign_ins: Arc::new(|| {
            async { Some(Box::new(|| {}) as Box<dyn FnOnce() + Send>) }.boxed()
        }),
        stop_work: Arc::new(move || {
            let held = lock(&data_lock)
                .take()
                .expect("the service transfers its lock once");
            async move { Ok(held) }.boxed()
        }),
        close_data_folder: Arc::new(|| async { Ok(()) }.boxed()),
        end_process: Arc::new(move || end_signal.notify_one()),
    }));

    let answer = erase.begin().await.expect("the keychain can be emptied");

    assert_eq!(
        answer.volume_folders_left,
        [FilesystemPath::new(text(&absent)).expect("a test path")]
    );
    assert!(!answer.is_volume_folder_list_unread);
    for gone in [&first, &second, &owed] {
        assert!(!gone.exists(), "{} is left", gone.display());
    }
    for user_folder in ["user-a", "user-b"] {
        assert!(
            !volumes.join(user_folder).join(&user).exists(),
            "the emptied {user_folder} is left"
        );
    }
    assert!(
        absent.join(&clone_name).exists(),
        "a folder whose volume is not connected stays"
    );
    tokio::time::timeout(Duration::from_secs(10), ended.notified())
        .await
        .expect("the erase ends the process");
}

fn record(calls: &CallLog, call: String) {
    lock(calls).push(call);
}

fn signed_in_account() -> ProviderAccountId {
    ProviderAccountId::new("account-1".to_owned()).expect("a test account id")
}

fn write_file(path: &Path) {
    fs::create_dir_all(path.parent().expect("the file has a folder")).expect("folder made");
    fs::write(path, "kept").expect("the file is written");
}

// Makes the daemon's database in `data`, on the daemon's schema.
fn make_database(data: &Path) -> rusqlite::Connection {
    fs::create_dir_all(data).expect("the data folder is made");
    open_database(
        &data.join(DAEMON_DATABASE_FILE_NAME),
        &schema_parts().into_schema(),
    )
    .expect("the database opens")
}

// Secret items over an empty in-memory store in the locked folder.
fn empty_secret_items(data_lock: &DataFolderLock) -> Arc<SecretItems> {
    SecretItems::new(SecretItemsStart {
        data_folder: data_lock.downgrade(),
        runs_while_logged_out: false,
        access: TestStoreAccess::new(CredentialStore::in_memory()) as _,
        call_timeout: Duration::from_secs(5),
    })
    .expect("the system gives random bytes")
}

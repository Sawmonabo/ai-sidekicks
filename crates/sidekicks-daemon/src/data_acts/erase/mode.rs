//! The `data erase` mode: everything the app keeps on this computer erased with the service
//! stopped. It makes the data folder when it is missing and takes its lock, so it is refused while
//! a service runs, and checks that the keychain can be emptied, refused with nothing changed when
//! it cannot. It then signs every account home it deletes out through the provider's own
//! sign-out, as the running erase does. It reports failed or uncertain sign-outs separately
//! from cleanup failures after a confirmed sign-out. The erase goes on. It then ends what
//! a stopped or crashed service left running, the children the orphan registry names and each
//! provider's recorded services, removes every session's own folder on another volume, naming
//! each it leaves, deletes every credential-store item the app made, then its managed files.
//! The mode installs no log, so its answer, one JSON object on its standard output,
//! names every failure.

use std::collections::HashMap;
use std::error::Error;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::daemon::data::DataEraseAccountListing;
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::provider::account::methods::ProviderSignOutOutcome;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::redaction::sanitize_failure_chain;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_provider::account::credential_home::{
    ACCOUNT_SIGN_OUT_BOUND, HomeSignOutLegs, sign_out_homes,
};
use sidekicks_provider::driver::HelperModeServices;
use sidekicks_provider::driver::contract::account::HelperModeAccountLegs;
use sidekicks_shell::orphan::guard::sweep_left_orphans;
use sidekicks_shell::orphan::sweep::OrphanSweepResult;
use sidekicks_std::error_description::describe_error;
use sidekicks_store::credential_store::items::SecretItems;
use sidekicks_store::credential_store::os::PlainItemsFile;
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::data_folder::removal::RemovalRoot;

use crate::daemon::process::DAEMON_STOP_DRAIN_BOUND;
use crate::daemon::wsl::offline::{OfflineRuntimes, locked_installations};
use crate::data_acts::erase::{
    DataEraseOutcome, erase_data, remove_every_volume_folder, stop_every_recorded_service,
};
use crate::data_acts::isolation::check_isolated_data_state;
use crate::data_acts::mode_outcome::{
    ModeFolders, hold_data_folder, login_session_secret_items, mode_secret_items, not_started,
    run_data_folder_mode, store_unavailable,
};
use crate::data_acts::provider_accounts::{
    ModeAccountsError, helper_mode_services_with_spawner, read_homes_to_erase,
};
use crate::provider_table::{PROVIDER_REGISTRATIONS, descriptor_of};

/// Runs the `data erase` mode. Writes its outcome on standard output and exits 0 once every account
/// signed out and everything is erased; exits 1 with `daemon.dataFolder.held` while the data folder
/// is held, `daemon.data.storeUnavailable` when the keychain cannot be emptied, both with nothing
/// changed, an internal error naming each failure otherwise, including failed account cleanup,
/// or, when the outcome cannot be written, that failure on standard error.
pub(crate) fn run_data_erase_mode(isolated_home: Option<&Path>) -> ExitCode {
    run_data_folder_mode("erase", isolated_home, |folders| {
        erase_data_folder(folders, isolated_home.is_some())
    })
}

// Takes the data folder and reaches the login session's secrets, then runs the erase's steps,
// the providers' legs reading the bundle captured from the login shell.
async fn erase_data_folder(folders: ModeFolders, is_isolated: bool) -> DaemonModeOutcome<()> {
    let lock = match hold_data_folder(&folders.data_folder).await {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    let spawner = match Spawner::new(tokio::runtime::Handle::current()) {
        Ok(spawner) => spawner,
        Err(error) => return not_started("could not start the erase's spawner", &error),
    };
    let installed = if wsl::CAN_HOST {
        match locked_installations(lock.root()).await {
            Ok(installed) => installed,
            Err(error) => return not_started("could not read the WSL installations", &error),
        }
    } else {
        HashMap::new()
    };
    let runtimes =
        match OfflineRuntimes::configure(&spawner, &folders.data_folder, is_isolated, installed) {
            Ok(runtimes) => runtimes,
            Err(error) => return not_started("could not prepare the distribution cleanup", &error),
        };
    if is_isolated {
        if let Err(error) = check_isolated_data_state(&folders.data_folder).await {
            return not_started("the isolated erase was refused", error.as_ref());
        }
        let secret_items = match mode_secret_items(&lock, Arc::new(PlainItemsFile)) {
            Ok(secret_items) => secret_items,
            Err(outcome) => return outcome,
        };
        if let Err(error) = super::storage::prepare(lock.root()).await {
            return not_started("service storage could not be erased safely", &error);
        }
        return finish_erase(lock, &secret_items, &spawner, &runtimes, Vec::new()).await;
    }
    let secret_items = match login_session_secret_items(&lock) {
        Ok(secret_items) => secret_items,
        Err(outcome) => return outcome,
    };
    erase_held_data_folder(
        lock,
        &secret_items,
        &spawner,
        &runtimes,
        helper_mode_services_with_spawner(&folders, spawner.clone()),
    )
    .await
}

// Checks the keychain, signs every account out with the bundle `account_services` gives, awaited
// only when an account is registered, then ends what a stopped service left, removes the sessions'
// folders on other volumes and erases, answering every failure and every folder left.
async fn erase_held_data_folder(
    lock: DataFolderLock,
    secret_items: &Arc<SecretItems>,
    spawner: &Spawner,
    runtimes: &OfflineRuntimes,
    account_services: impl Future<Output = Result<HelperModeServices, ModeAccountsError>>,
) -> DaemonModeOutcome<()> {
    if let Err(refusal) = secret_items.check_for_erase().await {
        return store_unavailable(refusal);
    }

    let data_folder = lock.root();
    if let Err(error) = super::storage::prepare(data_folder).await {
        return not_started("service storage could not be erased safely", &error);
    }
    let mut failures = sign_out_account_homes(data_folder, account_services).await;
    let not_ended = |failure: &(dyn Error + 'static)| {
        format!(
            "a process the erase had to end did not end: {}",
            describe_error(failure)
        )
    };
    // Report any children the sweep could not find or end before erasing the registry.
    if let Err(error) = data_folder.verify() {
        return not_started("the data folder changed before stopping children", &error);
    }
    match sweep_left_orphans(data_folder.path()).await {
        Ok(sweep) => failures.extend(describe_sweep_failures(sweep)),
        Err(failure) => failures.push(not_ended(&failure)),
    }
    let recorded_stops = PROVIDER_REGISTRATIONS
        .iter()
        .filter_map(|registration| registration.recorded_services.map(|services| services.stop));
    match stop_every_recorded_service(recorded_stops, data_folder).await {
        Ok(stops) => failures.extend(stops.iter().map(|failure| not_ended(failure))),
        Err(error) => return not_started("the data folder changed before cleanup", &error),
    }
    // No row names a session's folder on another volume once the store is gone.
    match remove_every_volume_folder(spawner, data_folder).await {
        Ok(left) => failures.extend(left.into_iter().map(|left| match left.removal_failure {
            None => format!(
                "a session's folder on a volume that is not connected was left: {}",
                left.folder.as_str()
            ),
            Some(failure) => format!(
                "a session's folder on another volume was left: {}: {}",
                left.folder.as_str(),
                describe_error(&failure)
            ),
        })),
        Err(failure) => failures.push(format!(
            "the sessions' folders on other volumes were not removed: {}",
            describe_error(&failure)
        )),
    }

    finish_erase(lock, secret_items, spawner, runtimes, failures).await
}

// The offline erase holds the lock exclusively. It needs one read, never a database writer.
async fn revoke_offline(
    data_folder: &RemovalRoot,
    secret_items: &Arc<SecretItems>,
) -> std::io::Result<()> {
    use sidekicks_platforms::{WallClock, WallClockTimer};
    use sidekicks_store::credential_store::service::KeychainService;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::connection::writer_open::DAEMON_DATABASE_FILE_NAME;
    use sidekicks_store::machine::hosted_account::read_hosted_account;

    data_folder.verify()?;
    let database = data_folder.path().join(DAEMON_DATABASE_FILE_NAME);
    let issuer = if tokio::fs::try_exists(&database)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                error = &error as &dyn Error,
                "the database path could not be read"
            );
            false
        }) {
        let reads = DatabaseReadPool::new(database, 1);
        let record = read_hosted_account(&reads).await;
        if let Err(error) = reads.close().await {
            tracing::warn!(
                error = &error as &dyn Error,
                "the erase database read could not close"
            );
        }
        match record {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the hosted sign-in could not be read at erase"
                );
                None
            }
        }
    } else {
        None
    };
    let clock: Arc<dyn WallClock> = match WallClockTimer::new() {
        Ok(clock) => Arc::new(clock),
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the account revoke clock could not start at erase"
            );
            return Ok(());
        }
    };
    data_folder.verify()?;
    let keychain = secret_items.keychain(KeychainService::HostedAccount);
    crate::hosted_account::revoke_before_erase(&keychain, &clock, issuer).await;
    data_folder.verify()
}

// Keeps the data lock through the final removal and reports anything the erase left.
async fn finish_erase(
    lock: DataFolderLock,
    secret_items: &Arc<SecretItems>,
    spawner: &Spawner,
    runtimes: &OfflineRuntimes,
    mut failures: Vec<String>,
) -> DaemonModeOutcome<()> {
    if let Err(error) = wsl::stop(spawner, DAEMON_STOP_DRAIN_BOUND).await {
        failures.push(format!("could not stop the distribution servers: {error}"));
        return DaemonModeOutcome::failed(failures.join("; "));
    }
    if let Err(error) = revoke_offline(lock.root(), secret_items).await {
        failures.push(format!("the data folder changed before cleanup: {error}"));
        return DaemonModeOutcome::failed(failures.join("; "));
    }
    match erase_data(secret_items, lock, spawner, Some(runtimes), || {
        async { Ok(()) }.boxed()
    })
    .await
    {
        DataEraseOutcome::Erased => {}
        DataEraseOutcome::SecretsKept(refusal) => failures.push(format!(
            "the erase kept the data folder, since the keychain refused an item: {}",
            describe_error(&refusal)
        )),
        DataEraseOutcome::FolderNotDeletedWhole(left) => {
            let entries: Vec<String> = left
                .entries
                .iter()
                .map(|entry| describe_error(entry))
                .collect();
            failures.push(format!(
                "the erase could not remove all service storage: {}",
                entries.join(", ")
            ));
        }
    }
    if failures.is_empty() {
        return DaemonModeOutcome::Result(());
    }
    DaemonModeOutcome::failed(failures.join("; "))
}

// Signs every account home an erase of `data_folder` deletes out through its provider's helper-mode
// legs over the bundle `account_services` gives, all at once and each within its bound, and
// reports each failure with the provider's receipt. An unreadable account does not prevent
// the rest from signing out. Starts nothing when there is no home to sign out.
async fn sign_out_account_homes(
    data_folder: &RemovalRoot,
    account_services: impl Future<Output = Result<HelperModeServices, ModeAccountsError>>,
) -> Vec<String> {
    let unreached = |failure: &ModeAccountsError| {
        vec![format!(
            "the provider accounts were not signed out: {}",
            describe_error(failure)
        )]
    };
    let homes = match read_homes_to_erase(data_folder.path()).await {
        Ok(homes) if homes.is_empty() => return Vec::new(),
        Ok(homes) => homes,
        Err(failure) => return unreached(&failure),
    };
    if let Err(error) = data_folder.verify() {
        return vec![format!(
            "the data folder changed before signing out: {error}"
        )];
    }
    let services = match account_services.await {
        Ok(services) => services,
        Err(failure) => return unreached(&failure),
    };
    if let Err(error) = data_folder.verify() {
        return vec![format!(
            "the data folder changed before signing out: {error}"
        )];
    }
    let legs: HashMap<&str, Arc<dyn HelperModeAccountLegs>> = PROVIDER_REGISTRATIONS
        .iter()
        .map(|registration| {
            (
                registration.descriptor.id,
                (registration.helper_mode_account_legs)(&services),
            )
        })
        .collect();
    let mut failures = Vec::new();
    let mut accounts = Vec::new();
    for home in homes {
        match home.sign_out() {
            Ok(account) => accounts.push(account),
            Err(unnamed) => failures.push(account_failure(
                provider_name(&home.home().provider),
                &home.home().account_id,
                home.listing,
                ProviderSignOutOutcome::Unchanged,
                &unnamed,
            )),
        }
    }
    let lookup = |provider: &ProviderId| {
        legs.get(provider.as_str())
            .map(|legs| HomeSignOutLegs::Offline(legs.as_ref()))
    };
    for failure in sign_out_homes(accounts, lookup, ACCOUNT_SIGN_OUT_BOUND).await {
        failures.push(account_failure(
            provider_name(failure.provider.as_str()),
            failure.account_id.as_str(),
            failure.listing,
            failure.sign_out_outcome,
            &failure.cause,
        ));
    }
    failures
}

// The name a person reads for the provider `provider` names, the id itself where no driver
// answers to it.
fn provider_name(provider: &str) -> &str {
    descriptor_of(provider).map_or(provider, |descriptor| descriptor.name)
}

// No row remains after erase. Name the account without inferring its login from a failure.
fn account_failure(
    provider: &str,
    account_id: &str,
    listing: DataEraseAccountListing,
    outcome: ProviderSignOutOutcome,
    cause: &(dyn Error + 'static),
) -> String {
    let account = match listing {
        DataEraseAccountListing::Listed => format!("the {provider} account {account_id}"),
        DataEraseAccountListing::Removed => {
            format!("the {provider} account {account_id}, removed from the list,")
        }
        DataEraseAccountListing::SignInUnfinished => {
            format!("the {provider} account {account_id} from a sign-in that did not finish")
        }
    };
    let result = match outcome {
        ProviderSignOutOutcome::Unchanged => "could not be signed out",
        ProviderSignOutOutcome::Uncertain => "did not confirm sign-out",
        ProviderSignOutOutcome::Confirmed => "signed out but cleanup failed",
    };
    let reason = sanitize_failure_chain(cause, PROVIDER_FAILURE_DETAIL_MAX_LEN);
    format!("{account} {result}: {reason}")
}

// What the sweep of the orphan registry could not do, each as one of the erase's failures: the
// registry it discarded unread, a failed search and each process it could not read or kill.
fn describe_sweep_failures(sweep: OrphanSweepResult) -> impl Iterator<Item = String> {
    let unread = sweep.unreadable_cause.map(|cause| {
        format!(
            "the children a stopped service left were not ended: their registry was discarded \
             unread because {cause}"
        )
    });
    let skipped = sweep.skipped.into_iter().map(|process| {
        format!(
            "a process the erase had to end did not end: {}",
            describe_error(&process)
        )
    });
    let listing = sweep.listing_error.map(|error| {
        format!(
            "the search for children a stopped service left failed: {}",
            describe_error(&error)
        )
    });
    unread.into_iter().chain(listing).chain(skipped)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use rusqlite::params;
    use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_platforms::{CredentialStore, Spawner, UnendedProcess};
    use sidekicks_provider::account::credential_home::CredentialHome;
    use sidekicks_provider::account::credential_home::marks::{mark_minted, mark_removed};
    use sidekicks_provider::account::registry::HomePlacements;
    use sidekicks_provider::command_search::ProviderCommandSearch;
    use sidekicks_provider::driver::HelperModeServices;
    use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
    use sidekicks_shell::orphan::sweep::OrphanSweepResult;
    use sidekicks_std::file::atomic_write::write_file_atomically;
    use sidekicks_store::credential_store::items::{SecretItems, SecretItemsStart};
    use sidekicks_store::credential_store::os::TestStoreAccess;
    use sidekicks_store::database::connection::writer_open::{
        DAEMON_DATABASE_FILE_NAME, open_database,
    };
    use tokio::runtime::Handle;

    use super::{describe_sweep_failures, erase_held_data_folder};
    use crate::daemon::schema::schema_parts;
    use crate::data_acts::mode_outcome::hold_data_folder;
    use crate::provider_table::PROVIDERS;

    // With two Claude Code accounts registered, a third removed from the list with its home kept
    // and a fourth minted by a sign-in that did not finish, the erase runs `claude auth logout`,
    // after the settings document, in each home while it still holds its files, and only then
    // deletes the homes; the second's, third's and fourth's sign-outs
    // exit 1, so the erase deletes every home and reports unconfirmed sign-outs, the third
    // as removed from the list and the fourth as from a sign-in that did not finish. Killed by the
    // sign-out skipped, by the sign-out run after the delete, by an early return on a failed
    // sign-out, by only the rows read, and by the removed or the unfinished account's line written
    // as a listed one.
    #[tokio::test]
    async fn the_offline_erase_signs_every_account_out_before_it_deletes() {
        let root = tempfile::tempdir().expect("a scratch folder is made");
        let data = root.path().join("data");
        let removed = "c".repeat(32);
        let unfinished = "d".repeat(32);
        let homes = ["account-1", "account-2", &removed, &unfinished]
            .map(|account| data.join("accounts").join(account));
        tokio::fs::create_dir_all(&data)
            .await
            .expect("the data folder is made");
        let connection = open_database(
            &data.join(DAEMON_DATABASE_FILE_NAME),
            &schema_parts().into_schema(),
        )
        .expect("the store opens");
        let now = WireInstant::now();
        for home in &homes {
            tokio::fs::create_dir_all(home.join("store"))
                .await
                .expect("the account's home is made");
            tokio::fs::write(home.join(".credentials.json"), "kept")
                .await
                .expect("the home holds a file");
        }
        let claude = ProviderId::new("claude".to_owned()).expect("the Claude Code provider id");
        let marked = [removed.as_str(), unfinished.as_str()]
            .map(|account| ProviderAccountId::new(account.to_owned()).expect("a test account id"));
        let descriptor = crate::provider_table::descriptor_of(claude.as_str());
        let select = |home: &Path| {
            CredentialHome::existing(home.to_owned(), descriptor)
                .expect("the account's directories are identified")
        };
        mark_removed(
            &data,
            &marked[0],
            &claude,
            descriptor,
            select(&homes[2]),
            HomePlacements::default(),
        )
        .expect("the removed account is marked");
        mark_minted(&data, &marked[1], &claude, descriptor)
            .expect("the unfinished sign-in is marked");
        for (home, is_default) in homes.iter().zip([1, 0]) {
            let identity = select(home).identity().expect("the home is selected");
            connection
                .execute(
                    "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
                       credential_home_identity, billing_mode, is_default, created_at, updated_at)
                     VALUES (?1, 'claude', ?2, ?5, 'unknown', ?3, ?4, ?4)",
                    params![
                        home.file_name()
                            .expect("the home has a name")
                            .to_str()
                            .expect("the home's name is text"),
                        home.to_str().expect("the home's path is text"),
                        is_default,
                        now.as_str(),
                        identity.to_stored().expect("the identity is recorded")
                    ],
                )
                .expect("the account is stored");
        }
        drop(connection);
        let programs = root.path().join("programs");
        tokio::fs::create_dir_all(&programs)
            .await
            .expect("the programs folder is made");
        // The stand-in records the settings flag and the subcommand after its document, one short
        // line a run, so the concurrent sign-outs' appends never interleave.
        let record = root.path().join("sign-outs");
        write_file_atomically(
            &programs.join("claude"),
            format!(
                "#!/bin/sh\nif [ -e \"$CLAUDE_CONFIG_DIR/.credentials.json\" ]; then held=whole; \
                 else held=gone; fi\nflag=$1; shift 2\nprintf '%s|%s %s|%s\\n' \
                 \"$CLAUDE_CONFIG_DIR\" \"$flag\" \"$*\" \"$held\" >> '{}'\n\
                 case \"$CLAUDE_CONFIG_DIR\" in */account-2|*/{removed}|*/{unfinished}) exit 1;; \
                 esac\n",
                record.display()
            ),
            0o755,
        )
        .await
        .expect("the stand-in is written");
        let spawner = Spawner::new(Handle::current()).expect("the spawner thread starts");
        let services = HelperModeServices {
            account_distributions: std::collections::HashMap::new(),
            command_search: Arc::new(ProviderCommandSearch::new(spawner.clone(), data.clone())),
            spawner,
            data_folder: data.clone(),
            provider_scratch_folder: root.path().join("scratch"),
            home_folder: root.path().join("home"),
            // A home of the test's own, so the sign-out hands over no one's own setup.
            base_environment: sidekicks_platforms::LoginEnvironment::fixed([
                (
                    "PATH".to_owned(),
                    format!("{}:/usr/bin:/bin", programs.display()),
                ),
                (
                    "HOME".to_owned(),
                    root.path().join("home").to_string_lossy().into_owned(),
                ),
            ]),
            reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(PROVIDERS)),
        };
        let lock = hold_data_folder(&data)
            .await
            .expect("the data folder is held");
        let secret_items = SecretItems::new(SecretItemsStart {
            data_folder: lock.downgrade(),
            runs_while_logged_out: false,
            access: TestStoreAccess::new(CredentialStore::in_memory()) as _,
            call_timeout: Duration::from_secs(5),
        })
        .expect("the system gives random bytes");

        let outcome = erase_held_data_folder(
            lock,
            &secret_items,
            &services.spawner.clone(),
            &super::OfflineRuntimes::default(),
            async { Ok(services) },
        )
        .await;

        let recorded = tokio::fs::read_to_string(&record)
            .await
            .expect("the accounts' sign-outs ran");
        let mut recorded: Vec<&str> = recorded.lines().collect();
        recorded.sort_unstable();
        let expected: Vec<String> = homes
            .iter()
            .map(|home| format!("{}|--settings auth logout|whole", home.display()))
            .collect();
        assert_eq!(recorded, expected);
        for home in &homes {
            assert!(!home.exists(), "the erase left an account's home");
        }
        let DaemonModeOutcome::Error(failure) = outcome else {
            panic!("an erase with unconfirmed sign-outs answered success");
        };
        for left in [
            "the Claude Code account account-2 did not confirm sign-out".to_owned(),
            format!(
                "the Claude Code account {removed}, removed from the list, did not confirm sign-out"
            ),
            format!(
                "the Claude Code account {unfinished} from a sign-in that did not finish did not \
                 confirm sign-out"
            ),
        ] {
            assert!(failure.message.contains(&left), "{}", failure.message);
        }
    }

    // Fails when the erase drops the orphan registry's unread cause or a process the sweep could
    // not end, so it answers success while a crashed run's child may still run.
    #[test]
    fn the_erase_answers_an_unread_registry_and_each_skipped_process() {
        let sweep = OrphanSweepResult {
            unreadable_cause: Some("its contents are invalid".to_owned()),
            skipped: vec![UnendedProcess {
                process_id: 4242,
                error: io::Error::from(io::ErrorKind::PermissionDenied),
            }],
            ..OrphanSweepResult::default()
        };

        let failures: Vec<String> = describe_sweep_failures(sweep).collect();

        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures[0].ends_with("its contents are invalid"),
            "{failures:?}"
        );
        assert!(failures[1].contains("4242"), "{failures:?}");
    }
}

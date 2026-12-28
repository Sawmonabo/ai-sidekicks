//! The modes that move the daemon's own secrets between the login keychain and the items file of a
//! Mac's service running while the person is logged out, run from the person's login session.
//!
//! - **`secrets move files|keychain`** holds the data folder's lock, so it is refused while a
//!   service runs. It first moves every registered account's provider sign-in kept in the login
//!   keychain the same way, one at a time, into its sign-in file going to the files and back into
//!   its keychain item going to the keychain. It then moves every item into the place it names,
//!   each written, read back and then deleted from its source, the place record naming the move
//!   until the last delete. Each sign-in's move takes the keychain's one turn, as every call on
//!   the items does, so no two calls meet one prompt. On refusal it tries to put each transfer
//!   back. The caller needs to know whether that succeeded before restarting the login agent,
//!   since a start resumes the direction recorded for unfinished item moves.
//! - **`secrets check keychain`** takes no lock and changes nothing the service keeps: it writes,
//!   reads back and deletes one value under an account of its own, so it runs while the service
//!   that runs while the person is logged out holds the folder.
//!
//! The installer's registration move first reports that the copies are ready. It keeps
//! the original lock and transfer receipts until the installer makes its decision.
//! Each mode reports its final outcome as one JSON line and installs no log.

use std::io::{self, Read as _};
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::daemon::mode_outcome::{
    DaemonModeOutcome, SecretsMoveRefusalDetails, SecretsMoveRollback,
};
use sidekicks_contracts::daemon::secrets_place::{
    RegistrationDecision, RegistrationStage, SecretsMoveDestination,
};
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_platforms::{
    KeychainItemRefusal, KeychainSignIn, LoginEnvironment, SignInMove, SignInMoveError,
    SignInTransfer, Spawner, sign_in_move,
};
use sidekicks_provider::account::homes::AccountHomesReadError;
use sidekicks_provider::driver::{ProviderAccountFolders, ProviderDescriptor};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::HeldWorkEnd;
use sidekicks_std::standard_output::write_json_line;
use sidekicks_store::credential_store::items::{
    MoveRefusal, ProviderMove, SecretItems, SecretItemsStart,
};
use sidekicks_store::credential_store::os::{
    CredentialStoreAccess, KEYCHAIN_CALL_TIMEOUT, KeychainTurn,
};
use sidekicks_store::credential_store::{KeychainRefusal, RecordCheck};
use sidekicks_store::data_folder::lock::{DataFolderAccess, DataFolderWork};
use sidekicks_store::data_folder::removal::RemovalRoot;

use crate::daemon::process::start::error::DaemonStartError;
use crate::data_acts::mode_outcome::{
    ModeFolders, hold_data_folder, keychain_unavailable, login_session_secret_items,
    login_session_store, not_started, run_data_folder_mode, store_unavailable, write_mode_outcome,
};
use crate::data_acts::provider_accounts::{
    helper_mode_services, helper_services_with_login, read_account_homes,
};
use crate::provider_table::{PROVIDER_REGISTRATIONS, table_descriptor_lookup};

// One registered account's provider sign-in kept in the login keychain, with its provider, which
// a refusal names.
struct ProviderSignIn {
    provider: &'static ProviderDescriptor,
    sign_in: KeychainSignIn,
    folders: ProviderAccountFolders,
}

/// Runs `secrets move <destination>`. Exits 0 once every provider sign-in and every item is in
/// the place `destination` names; exits 1 with `daemon.dataFolder.held` while the data folder is
/// held, `daemon.data.storeUnavailable` when a place refuses, a provider's sign-ins cannot be
/// moved or the secrets sit outside the pair, an internal error for a word no destination has, or,
/// when the outcome cannot be written, that failure on standard error.
pub(crate) fn run_secrets_move_mode(destination: &str, register: bool) -> ExitCode {
    let Some(destination) = SecretsMoveDestination::from_word(destination) else {
        return write_mode_outcome::<()>(
            "move",
            &DaemonModeOutcome::failed(format!("the secrets have no place named {destination}")),
        );
    };
    run_data_folder_mode("move", None, move |folders| {
        move_secrets(folders, destination, register)
    })
}

/// Runs `secrets check keychain`, holding no lock. Exits 0 once the login keychain took, gave back
/// and deleted a value; exits 1 with `daemon.data.storeUnavailable` when it refused or kept another
/// value, or, when the outcome cannot be written, that failure on standard error.
pub(crate) fn run_keychain_check_mode() -> ExitCode {
    run_data_folder_mode("check", None, |folders| async move {
        let check =
            match SecretItems::login_keychain_check(&folders.data_folder, &login_session_store()) {
                Ok(check) => check,
                Err(failure) => return not_started("the secrets could not be reached", &failure),
            };
        match check.await {
            Ok(()) => DaemonModeOutcome::Result(()),
            Err(refusal) => store_unavailable(refusal),
        }
    })
}

// Holds the data folder, reaches the secrets and names every sign-in to move before anything
// moves, then moves the provider sign-ins and then the secrets into `destination` under that hold.
async fn move_secrets(
    folders: ModeFolders,
    destination: SecretsMoveDestination,
    register: bool,
) -> DaemonModeOutcome<()> {
    let lock = match hold_data_folder(&folders.data_folder).await {
        Ok(lock) => lock,
        Err(outcome) => return outcome,
    };
    let secret_items = match login_session_secret_items(&lock) {
        Ok(secret_items) => secret_items,
        Err(outcome) => return outcome,
    };
    if let Err(refusal) = secret_items.check_move().await {
        return move_outcome(Err(MoveRefusal::Unchanged(refusal)));
    }
    let mut providers = match ProviderTransfers::prepare(
        &secret_items,
        lock.root(),
        &folders,
        None,
        sign_in_move().map(Arc::new),
        register,
    )
    .await
    {
        Ok(providers) => providers,
        Err(failure) => return DaemonModeOutcome::failed(failure.to_string()),
    };
    move_outcome(
        secret_items
            .move_to(destination, Some(&mut providers))
            .await,
    )
}

/// Resume a recorded move before any feature reads credentials. Only a normal start
/// on a system supporting sign-in moves can have registered login keychain items.
/// Fail startup if recovery cannot verify the original record or finish the move.
pub(crate) async fn start_secret_items(
    data_folder: DataFolderAccess,
    runs_while_logged_out: bool,
    access: Arc<dyn CredentialStoreAccess>,
    root: &RemovalRoot,
    home: &Path,
    login: Option<(&Spawner, &LoginEnvironment)>,
) -> Result<Arc<SecretItems>, DaemonStartError> {
    let items = SecretItems::new(SecretItemsStart {
        data_folder,
        runs_while_logged_out,
        access,
        call_timeout: KEYCHAIN_CALL_TIMEOUT,
    })
    .map_err(DaemonStartError::SecretItems)?;
    if login.is_some()
        && let Some(moves) = sign_in_move().map(Arc::new)
        && let Some(destination) = items
            .pending_move()
            .await
            .map_err(DaemonStartError::SecretsMove)?
    {
        let folders = ModeFolders {
            home_folder: home.to_owned(),
            data_folder: root.path().to_owned(),
        };
        let mut providers =
            ProviderTransfers::prepare(&items, root, &folders, login, Some(moves), false)
                .await
                .map_err(DaemonStartError::SecretsMove)?;
        items
            .move_to(destination, Some(&mut providers))
            .await
            .map_err(|failure| DaemonStartError::SecretsMove(failure.into()))?;
    }
    Ok(items)
}

struct ProviderTransfers {
    accounts: Option<Accounts>,
    register: bool,
}

struct Accounts {
    root: RemovalRoot,
    turn: KeychainTurn,
    spawner: Spawner,
    moves: Arc<SignInMove>,
    sign_ins: Vec<ProviderSignIn>,
    transfers: Vec<(usize, SignInTransfer)>,
}

impl ProviderTransfers {
    async fn prepare(
        items: &SecretItems,
        root: &RemovalRoot,
        folders: &ModeFolders,
        login: Option<(&Spawner, &LoginEnvironment)>,
        moves: Option<Arc<SignInMove>>,
        register: bool,
    ) -> Result<Self, KeychainRefusal> {
        let mut accounts = None;
        if let Some(moves) = moves
            && let Some((spawner, sign_ins)) = name_keychain_sign_ins(folders, login).await?
        {
            accounts = Some(Accounts {
                root: root.clone(),
                turn: items.keychain_turn(),
                spawner,
                moves,
                sign_ins,
                transfers: Vec::new(),
            });
        }
        Ok(Self { accounts, register })
    }
}

impl ProviderMove for ProviderTransfers {
    fn has_sign_ins(&self) -> bool {
        self.accounts
            .as_ref()
            .is_some_and(|accounts| !accounts.sign_ins.is_empty())
    }

    fn transfer(
        &mut self,
        destination: SecretsMoveDestination,
        _resumed: bool,
        check: RecordCheck,
    ) -> BoxFuture<'_, Result<(), MoveRefusal>> {
        Box::pin(async move {
            let Some(accounts) = &mut self.accounts else {
                return Ok(());
            };
            // An older direction may have just settled. None of its receipts belongs
            // to a new request in the opposite direction.
            accounts.transfers.clear();
            let turn = &accounts.turn;
            let step_bound = turn.call_timeout();
            transfer_all(&accounts.sign_ins, &mut accounts.transfers, |named| {
                let moves = Arc::clone(&accounts.moves);
                let spawner = accounts.spawner.clone();
                let selection = Selection::new(&accounts.root, named, &check);
                let sign_in = named.sign_in.clone();
                sign_in_turn(turn, &named.sign_in.service, move |hold| async move {
                    let verify = selection.verifier(hold);
                    match destination {
                        SecretsMoveDestination::LoggedOutServiceFile => {
                            moves
                                .move_into_file(&spawner, &sign_in, step_bound, verify)
                                .await
                        }
                        SecretsMoveDestination::OperatingSystem => {
                            moves
                                .move_into_keychain(&spawner, &sign_in, step_bound, verify)
                                .await
                        }
                    }
                })
            })
            .await
        })
    }

    fn confirm(
        &mut self,
        _destination: SecretsMoveDestination,
        _resumed: bool,
        check: RecordCheck,
    ) -> BoxFuture<'_, Result<(), MoveRefusal>> {
        Box::pin(async move {
            if !self.register {
                return Ok(());
            }
            // Keep the original receipts across the prompt. A changed sign-in
            // permits neither committing the move nor putting the copies back.
            let accounts = self.accounts.take();
            let (decision, accounts) = tokio::task::spawn_blocking(move || {
                let verify = || -> Result<(), KeychainRefusal> {
                    check()?;
                    let Some(accounts) = &accounts else {
                        return Ok(());
                    };
                    for account in &accounts.sign_ins {
                        account.folders.verify_entry().map_err(|error| {
                            unavailable("a registered sign-in folder changed during installation")
                                .with_failure(io::Error::from(error.kind()))
                        })?;
                    }
                    for (_, transfer) in &accounts.transfers {
                        transfer.verify().map_err(|error| {
                            unavailable(
                                "a transferred sign-in could not be verified during installation",
                            )
                            .with_failure(io::Error::from(error.kind()))
                        })?;
                    }
                    Ok(())
                };
                verify()?;
                let decision = registration_decision().map_err(|error| {
                    unavailable(
                        "the installer did not confirm whether the system service was registered",
                    )
                    .with_failure(io::Error::from(error.kind()))
                })?;
                verify()?;
                Ok::<_, KeychainRefusal>((decision, accounts))
            })
            .await
            .map_err(|error| {
                MoveRefusal::Unresolved(
                    unavailable("the registration decision was interrupted")
                        .with_failure(io::Error::from(error)),
                )
            })?
            .map_err(MoveRefusal::Unresolved)?;
            self.accounts = accounts;
            match decision {
                RegistrationDecision::Commit => Ok(()),
                RegistrationDecision::RollBack => Err(MoveRefusal::Unchanged(unavailable(
                    "the installer declined the credential move",
                ))),
            }
        })
    }

    fn rollback(&mut self, check: RecordCheck) -> BoxFuture<'_, Result<(), KeychainRefusal>> {
        Box::pin(async move {
            let Some(accounts) = &mut self.accounts else {
                return Ok(());
            };
            let turn = &accounts.turn;
            let step_bound = turn.call_timeout();
            put_back_all(
                &accounts.sign_ins,
                &mut accounts.transfers,
                |named, transfer| {
                    let moves = Arc::clone(&accounts.moves);
                    let spawner = accounts.spawner.clone();
                    let selection = Selection::new(&accounts.root, named, &check);
                    sign_in_turn(turn, &named.sign_in.service, move |hold| async move {
                        moves
                            .put_back(&spawner, transfer, step_bound, selection.verifier(hold))
                            .await
                    })
                },
            )
            .await
        })
    }
}

// The installer closes its pipe after one decision. EOF without a decision,
// interruption and malformed input cannot authorize a reversal.
fn registration_decision() -> io::Result<RegistrationDecision> {
    const DECISION_LIMIT: usize = 32;
    write_json_line(&DaemonModeOutcome::Result(RegistrationStage::Ready))?;
    // Both decisions are short JSON strings. Reject extra input without waiting for
    // an arbitrarily long stream to close.
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(DECISION_LIMIT as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() == DECISION_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&bytes).map_err(io::Error::from)
}

// The account, data root and direction selected before queueing travel with every
// blocking operation. The lock itself remains held even after a timed-out call.
struct Selection {
    root: RemovalRoot,
    folders: ProviderAccountFolders,
    check: RecordCheck,
}

impl Selection {
    fn new(root: &RemovalRoot, named: &ProviderSignIn, check: &RecordCheck) -> Self {
        Self {
            root: root.clone(),
            folders: named.folders.clone(),
            check: Arc::clone(check),
        }
    }

    fn verifier(self, held: DataFolderWork) -> impl Fn(&Path) -> io::Result<()> {
        move |parent| {
            let _hold = &held;
            if parent != self.folders.credential_store_folder {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            (self.check)().map_err(io::Error::other)?;
            let selected = self.root.select(parent)?;
            self.folders.verify_entry()?;
            selected.held().map(|_| ())
        }
    }
}

// A standalone keychain check has no folder admission. A transfer requires one,
// and even after a timeout the next keychain call must wait for the turn.
async fn sign_in_turn<Answer: Send + 'static, Work>(
    turn: &KeychainTurn,
    service: &str,
    work: impl FnOnce(DataFolderWork) -> Work + Send + 'static,
) -> Result<Answer, SignInMoveError>
where
    Work: Future<Output = Result<Answer, SignInMoveError>> + Send + 'static,
{
    let unavailable = || SignInMoveError::File(io::ErrorKind::NotConnected.into());
    let call = turn.run_held(
        service,
        move |held| async move {
            let held = held.ok_or_else(unavailable)?;
            work(held).await
        },
        Result::is_ok,
    );
    match call.await {
        Ok(Some(answer)) => answer,
        Ok(None) => Err(unavailable()),
        Err(HeldWorkEnd::Unanswered) => Err(SignInMoveError::Overran),
        Err(HeldWorkEnd::Interrupted(stopped)) => Err(SignInMoveError::Stopped(stopped.into())),
    }
}

// Resolve the registered accounts under the data lock. A service start has already
// captured its login environment, whereas an offline move needs one of its own.
async fn name_keychain_sign_ins(
    folders: &ModeFolders,
    login: Option<(&Spawner, &LoginEnvironment)>,
) -> Result<Option<(Spawner, Vec<ProviderSignIn>)>, KeychainRefusal> {
    let homes = read_account_homes(&folders.data_folder)
        .await
        .map_err(|failure| unavailable(describe_error(&failure)))?;
    if homes.is_empty() {
        return Ok(None);
    }
    let services = match login {
        Some((spawner, environment)) => {
            helper_services_with_login(folders, spawner.clone(), environment.clone()).await
        }
        None => helper_mode_services(folders).await,
    }
    .map_err(|failure| unavailable(describe_error(&failure)))?;
    let find_descriptor = table_descriptor_lookup();
    let mut sign_ins = Vec::new();
    for registration in PROVIDER_REGISTRATIONS {
        let legs = (registration.helper_mode_account_legs)(&services);
        for home in homes
            .iter()
            .filter(|home| home.provider == registration.descriptor.id)
        {
            let folders = home.folders(&find_descriptor).map_err(|error| {
                let refusal = unavailable("an account's folders are not known");
                if let AccountHomesReadError::UnnamedHome { .. } = error {
                    // The malformed row's identifier is not a diagnostic.
                    refusal.with_failure(io::Error::from(io::ErrorKind::InvalidData))
                } else {
                    refusal.with_failure(RedactedError::new(&error))
                }
            })?;
            if let Some(sign_in) = legs.keychain_sign_in(&folders).map_err(|error| {
                unavailable("an account's sign-in could not be named")
                    .with_failure(RedactedError::new(&error))
            })? {
                sign_ins.push(ProviderSignIn {
                    provider: registration.descriptor,
                    sign_in,
                    folders,
                });
            }
        }
    }
    Ok(Some((services.spawner, sign_ins)))
}

fn unavailable(reason: impl Into<std::borrow::Cow<'static, str>>) -> KeychainRefusal {
    KeychainRefusal::new(KeychainRefusalCause::Unavailable, reason)
}

fn move_outcome(result: Result<(), MoveRefusal>) -> DaemonModeOutcome<()> {
    let (refusal, rollback) = match result {
        Ok(()) => return DaemonModeOutcome::Result(()),
        Err(MoveRefusal::Unchanged(refusal)) => (refusal, SecretsMoveRollback::Confirmed),
        Err(MoveRefusal::Unresolved(refusal)) => (refusal, SecretsMoveRollback::Unconfirmed),
    };
    keychain_unavailable(
        SecretsMoveRefusalDetails {
            cause: refusal.cause(),
            rollback,
        },
        describe_error(&refusal),
    )
}

// A missing source may have a preexisting destination. Record only completed transfers.
async fn transfer_all<'accounts, Transfer, Work>(
    sign_ins: &'accounts [ProviderSignIn],
    transfers: &mut Vec<(usize, Transfer)>,
    move_one: impl Fn(&'accounts ProviderSignIn) -> Work,
) -> Result<(), MoveRefusal>
where
    Work: Future<Output = Result<Option<Transfer>, SignInMoveError>> + Send,
{
    for (index, named) in sign_ins.iter().enumerate() {
        match move_one(named).await {
            Ok(Some(transfer)) => transfers.push((index, transfer)),
            Ok(None) => {}
            Err(failure) => {
                let refusal = KeychainRefusal::new(
                    sign_in_refusal_cause(&failure),
                    format!(
                        "the {} sign-ins could not be moved: {}",
                        named.provider.name,
                        describe_error(&failure)
                    ),
                );
                return Err(if failure.is_rollback_confirmed() {
                    MoveRefusal::Unchanged(refusal)
                } else {
                    MoveRefusal::Unresolved(refusal)
                });
            }
        }
    }
    Ok(())
}

async fn put_back_all<'accounts, Transfer, Work>(
    sign_ins: &'accounts [ProviderSignIn],
    transfers: &mut Vec<(usize, Transfer)>,
    put_back: impl Fn(&'accounts ProviderSignIn, Transfer) -> Work,
) -> Result<(), KeychainRefusal>
where
    Work: Future<Output = Result<(), SignInMoveError>> + Send,
{
    let mut failures = Vec::new();
    while let Some((index, transfer)) = transfers.pop() {
        let named = &sign_ins[index];
        if let Err(failure) = put_back(named, transfer).await {
            failures.push(format!(
                "a {} sign-in it had moved could not be put back: {}",
                named.provider.name,
                describe_error(&failure)
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(unavailable(failures.join("; ")))
    }
}

// `locked` for a move a locked keychain refused, a copy left behind by one included, else
// `unavailable`.
fn sign_in_refusal_cause(refusal: &SignInMoveError) -> KeychainRefusalCause {
    match refusal {
        SignInMoveError::Keychain {
            refusal: KeychainItemRefusal::Locked,
            ..
        } => KeychainRefusalCause::Locked,
        SignInMoveError::CopyLeft { refusal, .. } => sign_in_refusal_cause(refusal),
        SignInMoveError::Keychain { .. }
        | SignInMoveError::File(_)
        | SignInMoveError::Write(_)
        | SignInMoveError::CopyDiffers { .. }
        | SignInMoveError::TooLongForTheKeychainTool { .. }
        | SignInMoveError::Overran
        | SignInMoveError::Stopped(_) => KeychainRefusalCause::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use rstest::rstest;
    use sidekicks_contracts::daemon::secrets_place::SecretsMoveDestination;
    use sidekicks_contracts::keychain::KeychainRefusalCause;
    use sidekicks_platforms::{KeychainItemRefusal, KeychainSignIn, SignInMoveError};
    use sidekicks_provider::driver::ProviderAccountFolders;
    use sidekicks_store::credential_store::KeychainRefusal;
    use sidekicks_store::credential_store::items::MoveRefusal;

    use super::{ProviderSignIn, put_back_all, transfer_all};
    use crate::provider_table::PROVIDER_REGISTRATIONS;

    // Two accounts' sign-ins move toward the files and either the second's keychain read or the
    // secrets' own move after both is refused as a locked keychain: every sign-in already in its
    // file is back in its item, and the refusal names the locked keychain with no put-back failure
    // beside it; where the first's move back is refused too, it stays in its file and the refusal
    // names it. Killed by the put-back skipped, and by a put-back's failure left unnamed.
    #[rstest]
    #[case::second_sign_in_refused("second", None)]
    #[case::secrets_move_refused("none", None)]
    #[case::put_back_refused("second", Some("first"))]
    #[tokio::test]
    async fn a_refused_move_puts_every_sign_in_moved_before_it_back(
        #[case] refused_account: &str,
        #[case] refused_put_back: Option<&str>,
    ) {
        let provider = PROVIDER_REGISTRATIONS[0].descriptor;
        let sign_ins = ["first", "second"].map(|account| ProviderSignIn {
            provider,
            folders: ProviderAccountFolders {
                configuration_folder: PathBuf::from(account),
                credential_store_folder: PathBuf::from(account),
                identity: None,
            },
            sign_in: KeychainSignIn {
                service: "service".to_owned(),
                account: account.to_owned(),
                file: PathBuf::from(account),
            },
        });
        let places: Mutex<HashMap<String, SecretsMoveDestination>> = Mutex::new(
            ["first", "second"]
                .map(|account| (account.to_owned(), SecretsMoveDestination::OperatingSystem))
                .into(),
        );
        let move_one = |toward: SecretsMoveDestination, sign_in: KeychainSignIn| {
            let places = &places;
            async move {
                let refused = match toward {
                    SecretsMoveDestination::LoggedOutServiceFile => Some(refused_account),
                    SecretsMoveDestination::OperatingSystem => refused_put_back,
                };
                if refused == Some(sign_in.account.as_str()) {
                    return Err(SignInMoveError::Keychain {
                        service: sign_in.service,
                        account: sign_in.account,
                        refusal: KeychainItemRefusal::Locked,
                    });
                }
                places
                    .lock()
                    .expect("the places are readable")
                    .insert(sign_in.account, toward);
                Ok(())
            }
        };

        let mut transfers = Vec::new();
        let moved = transfer_all(&sign_ins, &mut transfers, |named| async move {
            move_one(
                SecretsMoveDestination::LoggedOutServiceFile,
                named.sign_in.clone(),
            )
            .await?;
            Ok(Some(named.sign_in.clone()))
        })
        .await;
        let refusal = moved.err().unwrap_or_else(|| {
            MoveRefusal::Unchanged(KeychainRefusal::new(
                KeychainRefusalCause::Locked,
                "the login keychain is locked",
            ))
        });
        let reversal = put_back_all(&sign_ins, &mut transfers, |_, sign_in| {
            move_one(SecretsMoveDestination::OperatingSystem, sign_in)
        })
        .await;

        let places = places.into_inner().expect("the places are readable");
        for account in ["first", "second"] {
            let expected = if refused_put_back == Some(account) {
                SecretsMoveDestination::LoggedOutServiceFile
            } else {
                SecretsMoveDestination::OperatingSystem
            };
            assert_eq!(places[account], expected, "the {account} sign-in");
        }
        let MoveRefusal::Unchanged(refusal) = refusal else {
            panic!("a locked keychain changed the refused sign-in");
        };
        assert!(
            refusal
                .to_string()
                .ends_with("the login keychain is locked")
        );
        if refused_put_back.is_some() {
            let failure = reversal.expect_err("the put-back was refused");
            assert!(
                failure
                    .to_string()
                    .contains("sign-in it had moved could not be put back")
            );
        } else {
            reversal.expect("every moved sign-in was put back");
        }
    }
}

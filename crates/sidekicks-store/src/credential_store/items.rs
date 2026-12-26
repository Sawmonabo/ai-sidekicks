//! The daemon's secrets for one run: the place picked for them, the check that the place keeps what
//! it is given, the one seal of a Linux plain file once systemd's credential service seals for it,
//! and the erase of every item this install made.
//!
//! In the operating system's store each service's items are filed under the service's name marked
//! with a digest of the data folder's path, so two installs on one account, a second data folder or
//! a developer's daemon, keep their items apart, and an erase removes only its own. The items file
//! sits in the data folder, so its names carry no mark.
//!
//! - **The pick.** A start with a place record keeps its place. One without picks the operating
//!   system's store on macOS and Windows, the plain file for a Mac's service running while the
//!   person is logged out, and on Linux the sealed file where one is found, an items file that
//!   cannot be read refusing every call until the next start, and otherwise what a fresh probe
//!   through systemd's credential service shows: the sealed file where it seals bound to no boot
//!   state, a plain file found there sealed once as a later start seals a plain record's, and the
//!   plain file where it would bind the seal to the boot state, where no service listens, or where
//!   it refuses in one of the ways that mean it cannot seal on this computer. Any other failure
//!   refuses that call, and the next call probes again. The record is written before the place
//!   serves a call, so a refused first start records nothing and no call is served from a place
//!   left unrecorded. A record that cannot be read refuses every call and is left as it is.
//! - **The check.** The operating system's store and a plain file: write a random value under a
//!   fresh probe account, read it back, compare, then delete it, a failed delete only logged. The
//!   sealed file: seal a random value, read the key its header names, open it and compare, then
//!   open one existing item per key the file holds. A place that keeps another value refuses every
//!   call until the next start; one locked, missing or not answering refuses that call, and the
//!   next call checks again.
//! - **A sealed file that cannot be opened** is left byte for byte and refuses every call needing a
//!   secret, with the cause the status read names: the service gone or failing, the chip not
//!   available (an item sealed with the chip fails while the probe sealed without it), each checked
//!   again at the next call, or the key changed (an item fails under the key the probe opens with),
//!   latched until the next start. The probe and the open check each take a share of the call's
//!   time, so a service that gives no answer in it is named failing before the call runs out.
//! - **Sealing again.** A later start whose probe seals bound to no boot state seals a plain file's
//!   items once and records the sealed file, and seals again once each item sealed with a weaker
//!   key than the probe's. A pass that would seal any item downward is abandoned and the file kept.
//!   Each seal of a pass takes the probe's share of the call's time: one that runs out ends the
//!   pass; sealing a plain file then refuses the call, and the next call seals again. A pass the
//!   service or the file refuses starts no other until the next start, and one that comes back
//!   weaker leaves the plain file accepted for the run, a first start then recording the plain file
//!   for the seal's failure.
//!
//! A call waits for the place as for a turn, untimed, and then has its one time: a call with no
//! answer in that time reads `locked` from the operating system's store, where a prompt can hold
//! it, and `unavailable` from either file. A settle of the place keeps each step's own time: the
//! operating system's store counts its calls' time from their turn there, and the probe and the
//! open check take their share of a call's, so a call or a settle waiting behind another call's
//! prompt is delayed, never refused. A sealed write that runs out of time may still land; the items
//! file holds the item from its seal through the file write, so a retry waits for it and is never
//! overwritten by it.

use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use sidekicks_contracts::daemon::secrets_place::{PlaceRecord, SecretsPlace};
use sidekicks_contracts::daemon::status::{DaemonSecretsFileUnopened, DaemonSecretsPlainReason};
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_platforms::SealFailure;
use sidekicks_std::random_hex::random_hex;
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use self::sealed_file::{Probe, is_definite_refusal, log_boot_bound};
use self::state::{PlaceState, PlaceView, Readiness, RecordState, Verdict};
use crate::credential_store::file::{
    FileSecretKeychain, ItemsForm, ItemsReadFailure, SecretItemsFile,
};
use crate::credential_store::os::{
    CredentialStoreAccess, KeychainTurn, OsCredentialStore, OsSecretKeychain,
    SEAL_CHECK_TIMEOUT_DIVISOR, SecretsOffer,
};
pub use crate::credential_store::place::{MoveRefusal, ProviderMove};
use crate::credential_store::seal::SecretSeal;
use crate::credential_store::service::KeychainService;
use crate::credential_store::{
    ItemWrite, KeychainRefusal, RecordCheck, SecretKeychain, StoredItems, holds_value,
    tracked_removal,
};
use crate::data_folder::lock::DataFolderAccess;

mod erase;
mod place_move;
mod sealed_file;
mod state;
mod status;

// The random bytes of the check's value and of its probe account's name.
const PROBE_VALUE_BYTES: usize = 32;
const PROBE_ACCOUNT_BYTES: usize = 8;
const PROBE_PREFIX: &str = "store-verify-";

// The bytes of the data folder's digest that mark an install's names in the operating system's
// store.
const INSTALL_MARK_BYTES: usize = 4;

/// What the daemon's start hands its secret items.
pub struct SecretItemsStart {
    /// The original data folder selected when the process took its lock.
    pub data_folder: DataFolderAccess,
    /// Whether this is a Mac's service running while the person is logged out, which cannot reach
    /// the login keychain.
    pub runs_while_logged_out: bool,
    /// What this machine offers for the secrets.
    pub access: Arc<dyn CredentialStoreAccess>,
    /// How long one secret call may take, every wait included.
    pub call_timeout: Duration,
}

/// The daemon's secrets for one run; see the module doc. Built once at the start and shared by
/// every feature, each through its own service's `ItemsKeychain`.
pub struct SecretItems {
    /// The data folder, whose path marks this install's names in the operating system's store.
    data_folder: PathBuf,
    /// Whether this is a Mac's service running while the person is logged out.
    runs_while_logged_out: bool,
    /// What holds the secrets, in words for the service log.
    description: String,
    /// The turn every call on the operating system's store takes, a provider's own included.
    keychain_turn: KeychainTurn,
    /// The calls on the operating system's store, where the machine offers one.
    os_store: Option<Arc<OsCredentialStore>>,
    /// systemd's credential service, where the machine offers it.
    seal: Option<Arc<dyn SecretSeal>>,
    /// The items file, kept plain or sealed through `seal` as the place says; the file's lock is
    /// held over the one pass that turns it sealed.
    pub(super) items_file: Arc<SecretItemsFile>,
    /// Orders place record changes and selections even after a caller times out.
    pub(super) record_calls: Arc<AsyncMutex<bool>>,
    /// The check's account for this run, fresh at each start, so a leftover from another build is
    /// never touched.
    probe_account: String,
    /// How long one secret call may take.
    call_timeout: Duration,
    /// How long the seal service's probe and the sealed file's open check may each take, within a
    /// call's time.
    seal_check_timeout: Duration,
    /// The place and its check, read by every call and written by a pick, a check and a move.
    state: RwLock<PlaceState>,
    /// The place picked and why the sealed file cannot be opened, which `state` writes and the
    /// status read takes without waiting for a call that holds `state`.
    view: Arc<Mutex<PlaceView>>,
}

// A write-read-delete check's outcome.
enum Check {
    Accepted,
    Mismatch,
    Refused(KeychainRefusal),
}

/// One keychain service's items wherever this run keeps them; every call waits for the place
/// inside its one time.
pub struct ItemsKeychain {
    /// The run's secret items.
    items: Arc<SecretItems>,
    /// The service the items are filed under.
    service: KeychainService,
    /// The service's items in the operating system's store, where the machine offers one.
    os: Option<OsSecretKeychain>,
    /// The service's items in the items file kept plain.
    plain: FileSecretKeychain,
    /// The service's items in the items file sealed, where systemd's credential service is
    /// offered.
    sealed: Option<FileSecretKeychain>,
}

/// The name `service`'s items are filed under in the operating system's store for the install
/// whose data folder is `data_folder`: the service's name, a dash and a digest of the folder's
/// path, so the same folder always names the same items and another folder never does. The path is
/// read by its components, so a doubled separator, a `.` segment or a trailing separator names the
/// same items, and never resolved on disk, so a removed folder still names its items.
pub fn os_service_name(data_folder: &Path, service: KeychainService) -> String {
    let components: PathBuf = data_folder.components().collect();
    let digest = blake3::hash(components.as_os_str().as_encoded_bytes());
    let mark = base16ct::lower::encode_string(&digest.as_bytes()[..INSTALL_MARK_BYTES]);
    format!("{}-{mark}", service.as_str())
}

impl SecretItems {
    /// The secret items of the data folder and offer `start` names, nothing picked or checked
    /// yet. Fails with the random source's error when it gives no bytes for the probe account.
    pub fn new(start: SecretItemsStart) -> Result<Arc<Self>, getrandom::Error> {
        let SecretItemsStart {
            data_folder,
            runs_while_logged_out,
            access,
            call_timeout,
        } = start;
        let probe_account = probe_account()?;
        let items_file = SecretItemsFile::new(data_folder);
        let keychain_turn = KeychainTurn::for_folder(call_timeout, &items_file.data_folder);
        let (os_store, seal) = match access.offer() {
            SecretsOffer::OperatingSystem(open) => (
                Some(OsCredentialStore::new(open, keychain_turn.clone())),
                None,
            ),
            SecretsOffer::SealService(seal) => (None, Some(seal)),
            SecretsOffer::PlainFile => (None, None),
        };
        let view = Arc::new(Mutex::new(PlaceView::default()));
        Ok(Arc::new(Self {
            runs_while_logged_out,
            description: access.description(),
            keychain_turn,
            os_store,
            data_folder: items_file.data_folder.root().path().to_owned(),
            items_file,
            record_calls: Arc::new(AsyncMutex::new(false)),
            seal,
            probe_account,
            call_timeout,
            seal_check_timeout: call_timeout / SEAL_CHECK_TIMEOUT_DIVISOR,
            state: RwLock::new(PlaceState::new(Arc::clone(&view))),
            view,
        }))
    }

    /// The turn every call on the operating system's credential store takes, which a provider's
    /// own calls on that store take too, so no call meets another's prompt.
    pub fn keychain_turn(&self) -> KeychainTurn {
        self.keychain_turn.clone()
    }

    /// The items filed under `service`, which a feature reads and writes through its
    /// [`SecretKeychain`].
    pub fn keychain(self: &Arc<Self>, service: KeychainService) -> ItemsKeychain {
        ItemsKeychain {
            items: Arc::clone(self),
            service,
            os: self
                .os_store
                .as_ref()
                .map(|store| store.keychain(&os_service_name(&self.data_folder, service))),
            plain: self.items_file.keychain(service.as_str(), None),
            sealed: self.seal.as_ref().map(|seal| {
                self.items_file
                    .keychain(service.as_str(), Some(Arc::clone(seal)))
            }),
        }
    }

    // Serves one call: waits for the place, settles it when it is not, then runs `call` on the
    // keychain of the place while no move can start, a file's call within the call's time. The
    // wait for the place is a turn, untimed, and a settle's steps each keep their own time: the
    // operating system's store times its calls from their turn there and the seal service's
    // probe and the sealed file's check take their share, so a call or a settle waiting behind
    // another's prompt is delayed, never refused.
    async fn serve<'call, Answer: Send>(
        self: &'call Arc<Self>,
        keychain: &'call ItemsKeychain,
        call: impl FnOnce(&'call dyn StoredItems) -> BoxFuture<'call, Result<Answer, KeychainRefusal>>
        + Send,
    ) -> Result<Answer, KeychainRefusal> {
        let answer = async {
            let (state, place) = loop {
                let state = self.state.read().await;
                match state.readiness() {
                    Readiness::Ready(place) => break (state, place),
                    Readiness::Refused(refusal) => return Err(refusal),
                    Readiness::Unsettled => {}
                }
                drop(state);
                let mut state = self.state.write().await;
                self.settle_held(&mut state).await?;
            };
            let place_call = call(keychain.at(place)?);
            let answer = if place == SecretsPlace::OperatingSystem {
                place_call.await
            } else {
                tokio::time::timeout(self.call_timeout, place_call)
                    .await
                    .unwrap_or_else(|_elapsed| Err(self.out_of_time()))
            };
            drop(state);
            answer
        }
        .await;
        if let Err(refusal) = &answer {
            tracing::warn!(
                service = keychain.service.as_str(),
                error = refusal as &(dyn Error + 'static),
                "a keychain call was refused"
            );
        }
        answer
    }

    // The refusal of a call that ran out of time: `locked` where the operating system's store held
    // it, since a prompt can, and `unavailable` from either file, which nothing unlocks. A call
    // that ran out before the place was picked counts the store this run would pick first.
    fn out_of_time(&self) -> KeychainRefusal {
        let is_os_store = match PlaceView::read(&self.view).picked {
            Some(place) => place == SecretsPlace::OperatingSystem,
            None => self.os_store.is_some() && !self.runs_while_logged_out,
        };
        let cause = if is_os_store {
            KeychainRefusalCause::Locked
        } else {
            KeychainRefusalCause::Unavailable
        };
        KeychainRefusal::new(
            cause,
            format!("the keychain gave no answer within {:?}", self.call_timeout),
        )
    }

    /// Runs `step`, a file step nothing else bounds, within one call's time. Fails with
    /// [`KeychainRefusal`] when it runs out.
    pub(super) async fn within_call_time<Answer>(
        &self,
        step: impl Future<Output = Answer>,
    ) -> Result<Answer, KeychainRefusal> {
        tokio::time::timeout(self.call_timeout, step)
            .await
            .map_err(|elapsed| {
                KeychainRefusal::new(
                    KeychainRefusalCause::Unavailable,
                    format!(
                        "a step on the secrets gave no answer within {:?}",
                        self.call_timeout
                    ),
                )
                .with_failure(elapsed)
            })
    }

    // Reads the place record into `state` when this run has not read it yet.
    async fn read_record_once(&self, state: &mut PlaceState) -> Result<(), KeychainRefusal> {
        if !matches!(state.record, RecordState::Unread) {
            return Ok(());
        }
        let Some(file) = self.select_record().await? else {
            state.record = RecordState::Absent;
            return Ok(());
        };
        state.record = match self.parse_record(Arc::clone(&file)) {
            Ok(record) => RecordState::Present(record),
            Err(refusal) => {
                tracing::error!(
                    error = &refusal as &(dyn Error + 'static),
                    "the secrets' place record cannot be read, so every secret call is refused \
                     until it is fixed"
                );
                RecordState::Unreadable(refusal.reason().to_owned(), file)
            }
        };
        Ok(())
    }

    // Reads the record, picks the place and checks it, as far as each is not done yet, and answers
    // the place calls go to. Fails with the refusal the caller answers with.
    async fn settle_held(&self, state: &mut PlaceState) -> Result<SecretsPlace, KeychainRefusal> {
        self.read_record_once(state).await?;
        match state.readiness() {
            Readiness::Ready(place) => return Ok(place),
            Readiness::Refused(refusal) => return Err(refusal),
            Readiness::Unsettled => {}
        }
        let record = match &state.record {
            RecordState::Present(record) => Some(record.value),
            RecordState::Unread | RecordState::Unreadable(..) | RecordState::Absent => None,
        };
        let place = match record {
            Some(record) => match record.moving_to() {
                // Only startup or the move command can include the registered
                // provider sign-ins. A feature reading one item cannot settle them.
                Some(_) => {
                    return Err(KeychainRefusal::new(
                        KeychainRefusalCause::Unavailable,
                        "the move of sign-ins and secrets has not finished",
                    ));
                }
                None => self.settle_recorded(state, record.place()).await?,
            },
            None => self.settle_first(state).await?,
        };
        tracing::info!(
            place = ?place,
            is_recorded = matches!(state.record, RecordState::Present(_)),
            store = self.description,
            "the daemon's secrets have their place"
        );
        Ok(place)
    }

    // Picks the place at a first start, checks it and records it once it passes.
    async fn settle_first(&self, state: &mut PlaceState) -> Result<SecretsPlace, KeychainRefusal> {
        let place = if self.runs_while_logged_out {
            SecretsPlace::LoggedOutServiceFile
        } else if let Some(seal) = &self.seal {
            // The file's form is read before any probe: a sealed file keeps its place, and one that
            // cannot be read latches the service as failing for the run.
            let form = match self.items_file.form_on_disk().await {
                Ok(form) => form,
                Err(ItemsReadFailure::Unreadable(unreadable)) => {
                    return Err(self.latch_unreadable(state, &unreadable));
                }
                Err(ItemsReadFailure::Refused(refusal)) => return Err(refusal),
            };
            if form == Some(ItemsForm::Sealed) {
                self.record(state, SecretsPlace::SealedFile).await?;
                return self.settle_sealed(state).await;
            }
            match self.probe(seal.as_ref()).await? {
                Probe::Sealed(header) if !header.is_boot_bound() => {
                    if form.is_none() {
                        self.open_sealed(state, header).await?;
                        self.record(state, SecretsPlace::SealedFile).await?;
                        return Ok(state.accept(SecretsPlace::SealedFile));
                    }
                    // A plain file left with no record is sealed once, as a plain record's is, and
                    // kept plain for the run once systemd's credential service refuses a seal.
                    if !state.is_pass_refused
                        && let Some(place) = self.seal_plain_file(state, header).await?
                    {
                        return Ok(place);
                    }
                    SecretsPlace::PlainFile {
                        reason: Some(DaemonSecretsPlainReason::SealFailed),
                    }
                }
                Probe::Sealed(header) => {
                    log_boot_bound(header);
                    SecretsPlace::PlainFile {
                        reason: Some(DaemonSecretsPlainReason::BootBound),
                    }
                }
                Probe::Failed(SealFailure::NoService(failure)) => {
                    tracing::warn!(
                        error = &failure as &(dyn Error + 'static),
                        file = %self.items_file.file_path().display(),
                        "systemd's credential service is not running, so the secrets are kept \
                         plain in the items file"
                    );
                    SecretsPlace::PlainFile {
                        reason: Some(DaemonSecretsPlainReason::NoSealService),
                    }
                }
                Probe::Failed(failure) if is_definite_refusal(&failure) => {
                    tracing::warn!(
                        error = &failure as &(dyn Error + 'static),
                        file = %self.items_file.file_path().display(),
                        "systemd's credential service cannot seal on this computer, so the \
                         secrets are kept plain in the items file"
                    );
                    SecretsPlace::PlainFile {
                        reason: Some(DaemonSecretsPlainReason::SealFailed),
                    }
                }
                Probe::Failed(failure) => return Err(seal_refused(failure)),
                Probe::NoAnswer => return Err(self.no_answer()),
                Probe::Mismatch => {
                    state.verdict = Verdict::Mismatch;
                    log_mismatch();
                    return Err(mismatch());
                }
            }
        } else if self.os_store.is_some() {
            SecretsPlace::OperatingSystem
        } else {
            // The plain file is the store this daemon was given, so no seal was passed over.
            SecretsPlace::PlainFile { reason: None }
        };
        self.check_written(state, place).await?;
        self.record(state, place).await?;
        Ok(state.accept(place))
    }

    // Checks the place `recorded` names, sealing a Linux plain file once the service seals for it
    // and recording a plain file's reason again when this start's probe gives another.
    async fn settle_recorded(
        &self,
        state: &mut PlaceState,
        recorded: SecretsPlace,
    ) -> Result<SecretsPlace, KeychainRefusal> {
        let reason = match recorded {
            SecretsPlace::OperatingSystem | SecretsPlace::LoggedOutServiceFile => {
                self.check_written(state, recorded).await?;
                return Ok(state.accept(recorded));
            }
            SecretsPlace::SealedFile => return self.settle_sealed(state).await,
            SecretsPlace::PlainFile { reason } => reason,
        };
        let Some(seal) = &self.seal else {
            self.check_written(state, recorded).await?;
            return Ok(state.accept(recorded));
        };
        // A pass that sealed the file and stopped before its record leaves the sealed form under
        // this record, which moves with no seal.
        if self.items_file.form_on_disk().await? == Some(ItemsForm::Sealed) {
            self.record(state, SecretsPlace::SealedFile).await?;
            return self.settle_sealed(state).await;
        }
        // The reason this start's probe gives, where it gives one.
        let reason_now = match self.probe(seal.as_ref()).await? {
            Probe::Sealed(header) if !header.is_boot_bound() => {
                if !state.is_pass_refused
                    && let Some(place) = self.seal_plain_file(state, header).await?
                {
                    return Ok(place);
                }
                None
            }
            Probe::Sealed(header) => {
                log_boot_bound(header);
                Some(DaemonSecretsPlainReason::BootBound)
            }
            Probe::Failed(SealFailure::NoService(failure)) => {
                tracing::info!(
                    error = &failure as &(dyn Error + 'static),
                    "systemd's credential service is not running, so the secrets stay plain"
                );
                Some(DaemonSecretsPlainReason::NoSealService)
            }
            Probe::Failed(failure) => {
                tracing::info!(
                    error = &failure as &(dyn Error + 'static),
                    "systemd's credential service did not seal the check's value, so the secrets \
                     stay plain until a later start"
                );
                None
            }
            Probe::NoAnswer => {
                tracing::info!(
                    timeout = ?self.seal_check_timeout,
                    "systemd's credential service gave no answer in time, so the secrets stay \
                     plain until a later start"
                );
                None
            }
            Probe::Mismatch => {
                log_mismatch();
                None
            }
        };
        let place = match reason_now {
            Some(now) if Some(now) != reason => {
                let place = SecretsPlace::PlainFile { reason: Some(now) };
                self.record(state, place).await?;
                place
            }
            Some(_) | None => recorded,
        };
        self.check_written(state, place).await?;
        Ok(state.accept(place))
    }

    // Runs the write-read-delete check on `place`; the caller accepts it once its record names
    // it. Fails with the refusal the caller answers with.
    async fn check_written(
        &self,
        state: &mut PlaceState,
        place: SecretsPlace,
    ) -> Result<(), KeychainRefusal> {
        match self.check(place, None).await {
            Check::Accepted => Ok(()),
            Check::Mismatch => {
                state.verdict = Verdict::Mismatch;
                log_mismatch();
                Err(mismatch())
            }
            Check::Refused(refusal) => Err(refusal),
        }
    }

    // Records `place` when the record names another, keeping this run's record in step.
    async fn record(
        &self,
        state: &mut PlaceState,
        place: SecretsPlace,
    ) -> Result<(), KeychainRefusal> {
        let record = PlaceRecord::settled(place);
        let previous = match &state.record {
            RecordState::Present(present) if present.value == record => return Ok(()),
            RecordState::Present(present) => Some(present.clone()),
            RecordState::Absent => None,
            RecordState::Unreadable(reason, _) => return Err(unreadable_record(reason)),
            RecordState::Unread => unreachable!("the place was read before recording it"),
        };
        // An abandoned wait may still publish. The next decision must read
        // behind that worker instead of using the earlier record.
        state.reset(RecordState::Unread);
        let written = self.write_record(previous.as_ref(), record).await?;
        state.record = RecordState::Present(written);
        Ok(())
    }

    // Writes a random value under this run's probe account in `place`, reads it back, compares
    // and deletes it.
    async fn check(&self, place: SecretsPlace, record: Option<RecordCheck>) -> Check {
        let keychain = match self.place_keychain(place, KeychainService::Probe) {
            Ok(keychain) => keychain,
            Err(refusal) => return Check::Refused(refusal),
        };
        Self::check_keychain(keychain.as_ref(), &self.probe_account, record).await
    }

    async fn check_keychain(
        keychain: &dyn StoredItems,
        account: &str,
        record: Option<RecordCheck>,
    ) -> Check {
        let value = match random_value() {
            Ok(value) => value,
            Err(refusal) => return Check::Refused(refusal),
        };
        if let Err(refusal) = keychain
            .write_held(account, &value, ItemWrite::Replace(record.clone()))
            .await
        {
            return Check::Refused(refusal);
        }
        let kept = match keychain.read(account).await {
            Ok(kept) => kept,
            Err(refusal) => return Check::Refused(refusal),
        };
        let expected = record.map(|check| (&value, check));
        if let Err(refusal) =
            tracked_removal(|absent| keychain.remove_confirming(account, expected, absent)).await
        {
            tracing::warn!(
                error = &refusal as &(dyn Error + 'static),
                "the store check's item could not be deleted; an erase removes it"
            );
        }
        if holds_value(kept.as_ref(), &value) {
            Check::Accepted
        } else {
            Check::Mismatch
        }
    }

    // The keychain of `service` in `place`. Fails with [`KeychainRefusal`] where this machine
    // does not offer the place.
    fn place_keychain(
        &self,
        place: SecretsPlace,
        service: KeychainService,
    ) -> Result<Box<dyn StoredItems>, KeychainRefusal> {
        Ok(match place {
            SecretsPlace::OperatingSystem => Box::new(
                self.os_store
                    .as_ref()
                    .ok_or_else(not_offered)?
                    .keychain(&os_service_name(&self.data_folder, service)),
            ),
            SecretsPlace::SealedFile => Box::new(
                self.items_file
                    .keychain(service.as_str(), Some(Arc::clone(self.seal_service()?))),
            ),
            SecretsPlace::PlainFile { .. } | SecretsPlace::LoggedOutServiceFile => {
                Box::new(self.items_file.keychain(service.as_str(), None))
            }
        })
    }

    // systemd's credential service. Fails with [`KeychainRefusal`] where it is not offered.
    fn seal_service(&self) -> Result<&Arc<dyn SecretSeal>, KeychainRefusal> {
        self.seal.as_ref().ok_or_else(not_offered)
    }
}

impl ItemsKeychain {
    // The service's keychain in `place`. Fails with [`KeychainRefusal`] where this machine does
    // not offer the place.
    fn at(&self, place: SecretsPlace) -> Result<&dyn StoredItems, KeychainRefusal> {
        Ok(match place {
            SecretsPlace::OperatingSystem => self.os.as_ref().ok_or_else(not_offered)?,
            SecretsPlace::SealedFile => self.sealed.as_ref().ok_or_else(not_offered)?,
            SecretsPlace::PlainFile { .. } | SecretsPlace::LoggedOutServiceFile => &self.plain,
        })
    }
}

impl SecretKeychain for ItemsKeychain {
    fn write<'call>(
        &'call self,
        account: &'call str,
        value: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), KeychainRefusal>> {
        Box::pin(
            self.items
                .serve(self, move |keychain| keychain.write(account, value)),
        )
    }

    fn read<'call>(
        &'call self,
        account: &'call str,
    ) -> BoxFuture<'call, Result<Option<SecretString>, KeychainRefusal>> {
        Box::pin(
            self.items
                .serve(self, move |keychain| keychain.read(account)),
        )
    }

    fn remove<'call>(
        &'call self,
        account: &'call str,
    ) -> BoxFuture<'call, Result<bool, KeychainRefusal>> {
        tracked_removal(move |absent| {
            Box::pin(self.items.serve(self, move |keychain| {
                keychain.remove_confirming(account, None, absent)
            }))
        })
    }

    fn accounts(&self) -> BoxFuture<'_, Result<Vec<String>, KeychainRefusal>> {
        Box::pin(self.items.serve(self, |keychain| keychain.accounts()))
    }

    fn cleanup_accounts(
        &self,
        registered: HashSet<String>,
        can_remove: Box<dyn Fn(&str) -> bool + Send>,
        unlisted: Box<dyn FnOnce(HashSet<String>) + Send>,
    ) -> BoxFuture<'_, Result<(), KeychainRefusal>> {
        Box::pin(self.items.serve(self, move |keychain| {
            keychain.cleanup_accounts(registered, can_remove, unlisted)
        }))
    }
}

fn probe_account() -> Result<String, getrandom::Error> {
    Ok(format!(
        "{PROBE_PREFIX}{}",
        random_hex(PROBE_ACCOUNT_BYTES)?
    ))
}

/// Recognize the exact names and values this store writes for a check.
pub(super) fn is_probe(account: &str, value: &SecretString) -> bool {
    fn is_random_hex(text: &str, bytes: usize) -> bool {
        text.len() == 2 * bytes
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }
    account
        .strip_prefix(PROBE_PREFIX)
        .is_some_and(|suffix| is_random_hex(suffix, PROBE_ACCOUNT_BYTES))
        && is_random_hex(value.expose_secret(), PROBE_VALUE_BYTES)
}

// A random value for a check.
fn random_value() -> Result<SecretString, KeychainRefusal> {
    random_hex(PROBE_VALUE_BYTES)
        .map(SecretString::from)
        .map_err(|failure| {
            KeychainRefusal::new(
                KeychainRefusalCause::Unavailable,
                "the system gave no random bytes for the store's check",
            )
            .with_failure(failure)
        })
}

fn log_mismatch() {
    tracing::error!(
        "the secrets' place kept another value than the one written, so every secret call is \
         refused until the next start"
    );
}

fn unreadable_record(reason: &str) -> KeychainRefusal {
    KeychainRefusal::new(KeychainRefusalCause::Unavailable, reason.to_owned())
}

fn mismatch() -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        "the store kept another value than the one written, so it is not used until the next start",
    )
}

fn cannot_open(cause: DaemonSecretsFileUnopened) -> KeychainRefusal {
    let why = match cause {
        DaemonSecretsFileUnopened::SealServiceMissing => {
            "systemd's credential service is not running, or cannot open the key form that sealed \
             them"
        }
        DaemonSecretsFileUnopened::SealServiceFailing => {
            "systemd's credential service does not answer, or their file cannot be read"
        }
        DaemonSecretsFileUnopened::ChipUnavailable => "the security chip cannot be used",
        DaemonSecretsFileUnopened::KeyChanged => "the key they were sealed with is gone",
    };
    KeychainRefusal::of_unopened_secrets_file(format!("the sealed secrets cannot be opened: {why}"))
}

fn seal_refused(failure: SealFailure) -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        "systemd's credential service did not seal the check's value",
    )
    .with_failure(failure)
}

fn not_offered() -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        "the secrets are recorded in a place this computer does not offer",
    )
}

#[cfg(test)]
mod tests;

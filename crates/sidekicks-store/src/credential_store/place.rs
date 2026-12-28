//! Where this machine keeps the daemon's secrets, recorded in the data folder, and the move of
//! every item from one place to the other.
//!
//! The record, `secrets-place.json` (mode 0600), names the place picked at the first start that
//! accepted one, so a later start keeps it whatever it finds: a start whose credential service is
//! gone or failing would otherwise pick the plain file and strand the sealed items. A later start
//! changes it in one way only, from a Linux plain file to the sealed file once systemd's credential
//! service seals without binding to the boot state, and the relink removes it with a sealed file
//! that cannot be opened, so the place is picked again. It sits in the data folder, never in the
//! database or the settings file, which a backup holds, so a restore onto another machine carries
//! no pick, and an erase removes it with the folder.
//!
//! A move records its direction before moving provider sign-ins or daemon items. It reads each
//! copy back before deleting its source, then settles only after the requested operation is
//! confirmed. Each step can run again, so a
//! move a crash stopped partway finishes in the same direction, and an item is deleted only once
//! its copy read back. A move begun from a settled record that a call refuses is put back instead:
//! each item whose delete it began is written back at its source, a refused delete counted as one
//! that may still land, each copy whose item is whole at its source is deleted from the
//! destination unless already present there, and the record names the source alone again.
//! A changed item or uncertain restoration is reported and its remaining copy is kept.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use secrecy::SecretString;
use sidekicks_contracts::daemon::secrets_place::{
    PLACE_RECORD_BYTES, PlaceRecord, PlaceRecordReadError, SECRETS_PLACE_RECORD_FILE_NAME,
    SecretsMoveDestination, SecretsPlace, parse_place_record,
};
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_platforms::{RegularFileChange, open_file_identity};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::atomic_write::write_and_flush_swept;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};

use crate::credential_store::file::{FileRemoval, sweep_target};
use crate::credential_store::items::SecretItems;
use crate::credential_store::service::KeychainService;
use crate::credential_store::{
    CopyResult, ItemWrite, KeychainRefusal, RecordCheck, StoredItems, holds_value, tracked_removal,
};
use crate::data_folder::removal::RemovalRoot;
use tokio::sync::oneshot;

const RECORD_FILE_MODE: u32 = 0o600;

/// Provider work under the daemon's selected move record. Keep the transfers
/// made by this direction until the store confirms it or asks for rollback.
/// Use the supplied check inside each worker before changing either place.
pub trait ProviderMove: Send {
    /// Whether this installation has registered sign-ins to move before
    /// the daemon has made its first place selection.
    fn has_sign_ins(&self) -> bool;

    /// Move registered sign-ins in the recorded direction. A resumed move
    /// must preserve all earlier transfers. Report uncertain changes as unresolved.
    fn transfer(
        &mut self,
        destination: SecretsMoveDestination,
        resumed: bool,
        check: RecordCheck,
    ) -> BoxFuture<'_, Result<(), MoveRefusal>>;

    /// Decide whether the requested move can settle, including when no transfer
    /// was needed. Refuse before committing to allow a new move to roll back.
    fn confirm(
        &mut self,
        destination: SecretsMoveDestination,
        resumed: bool,
        check: RecordCheck,
    ) -> BoxFuture<'_, Result<(), MoveRefusal>>;

    /// Reverse only this new direction's confirmed transfers. Fail if any
    /// transfer cannot be put back or its selection has changed.
    fn rollback(&mut self, check: RecordCheck) -> BoxFuture<'_, Result<(), KeychainRefusal>>;
}

/// The only move admitted without a record is the first installation from
/// the login keychain, with registered sign-ins to move into files.
pub(super) fn move_source(selected: Option<&SelectedRecord>) -> SecretsPlace {
    selected.map_or(SecretsPlace::OperatingSystem, |record| record.value.place())
}

/// Where this direction takes the items.
pub(super) fn pair_place(destination: SecretsMoveDestination) -> SecretsPlace {
    match destination {
        SecretsMoveDestination::LoggedOutServiceFile => SecretsPlace::LoggedOutServiceFile,
        SecretsMoveDestination::OperatingSystem => SecretsPlace::OperatingSystem,
    }
}

/// Whether a refused move left the original place intact.
#[derive(Debug)]
pub enum MoveRefusal {
    /// The move never started or every change was put back.
    Unchanged(KeychainRefusal),
    /// A recorded move was in progress or the original state could not be confirmed.
    Unresolved(KeychainRefusal),
}

impl From<MoveRefusal> for KeychainRefusal {
    fn from(failure: MoveRefusal) -> Self {
        match failure {
            MoveRefusal::Unchanged(refusal) | MoveRefusal::Unresolved(refusal) => refusal,
        }
    }
}

/// Keep the record's handle through the move, including any rollback.
#[derive(Clone)]
pub(super) struct SelectedRecord {
    /// Where this record says the secrets live.
    pub(super) value: PlaceRecord,
    /// The single-name file that supplied this decision.
    pub(super) snapshot: Arc<FileSnapshot>,
}

fn read_snapshot(root: &RemovalRoot, path: &Path) -> io::Result<Option<Arc<FileSnapshot>>> {
    Ok(FileSnapshot::read_isolated(root.held()?, path, PLACE_RECORD_BYTES)?.map(Arc::new))
}

fn require_record(
    root: &RemovalRoot,
    path: &Path,
    expected: Option<&FileSnapshot>,
) -> io::Result<()> {
    let matches = match expected {
        Some(file) => file.matches_isolated(root.held()?, path)?,
        None => read_snapshot(root, path)?.is_none(),
    };
    if !matches {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

impl SecretItems {
    fn record_path(&self) -> PathBuf {
        self.items_file
            .data_folder
            .root()
            .path()
            .join(SECRETS_PLACE_RECORD_FILE_NAME)
    }

    // A canceled caller can leave a worker finishing a publication or unlink. Keep
    // its turn until the worker returns, including for the next stateful read.
    async fn record_work<T: Send + 'static>(
        &self,
        work: impl FnOnce(&RemovalRoot, &Path) -> io::Result<T> + Send + 'static,
    ) -> Result<io::Result<T>, KeychainRefusal> {
        self.within_call_time(async {
            let mut clean = Arc::clone(&self.record_calls).lock_owned().await;
            let path = self.record_path();
            self.items_file
                .data_folder
                .mutate(move |root| {
                    if !*clean {
                        sweep_target(root, SECRETS_PLACE_RECORD_FILE_NAME)?;
                    }
                    *clean = false;
                    let result = work(root, &path)?;
                    *clean = true;
                    Ok(result)
                })
                .await?
        })
        .await
    }

    /// Read the current record without taking a turn or changing any files.
    /// Fail on a displaced parent, unsafe file or malformed record.
    pub(super) async fn inspect_record(&self) -> Result<Option<SelectedRecord>, KeychainRefusal> {
        let root = self.items_file.data_folder.root().clone();
        let path = self.record_path();
        let file = read_within_ceiling(&path, move |path| read_snapshot(&root, path))
            .await
            .map_err(|error| unreadable(&path, PlaceRecordReadError::Read(error)))?;
        file.map(|file| self.parse_record(file)).transpose()
    }

    /// Report the place without retaining the selection. Fail if the record cannot be read.
    pub(super) async fn record_snapshot(&self) -> Result<Option<PlaceRecord>, KeychainRefusal> {
        Ok(self.inspect_record().await?.map(|record| record.value))
    }

    /// Select the record for a decision or an erase, retaining its identity even
    /// if the contents are malformed. Refuse unsafe files and displaced folders.
    pub(super) async fn select_record(&self) -> Result<Option<Arc<FileSnapshot>>, KeychainRefusal> {
        self.record_work(read_snapshot)
            .await?
            .map_err(|error| unreadable(&self.record_path(), PlaceRecordReadError::Read(error)))
    }

    /// Parse the selected record without reopening it. Fail on malformed data.
    pub(super) fn parse_record(
        &self,
        snapshot: Arc<FileSnapshot>,
    ) -> Result<SelectedRecord, KeychainRefusal> {
        let value = parse_place_record(&snapshot.bytes)
            .map_err(|error| unreadable(&self.record_path(), error))?;
        Ok(SelectedRecord { value, snapshot })
    }

    /// Recheck the selected file before a destructive step. A change refuses the step.
    pub(super) async fn verify_record(
        &self,
        selected: Option<&Arc<FileSnapshot>>,
    ) -> Result<(), KeychainRefusal> {
        let snapshot = selected.cloned();
        self.record_work(move |root, path| require_record(root, path, snapshot.as_deref()))
            .await?
            .map_err(|error| record_failure(&self.record_path(), error))
    }

    /// Recheck the original folder and record in the worker committing a change.
    /// A changed selection must stop even an optional sweep.
    pub(super) fn record_check(&self, selected: Option<&Arc<FileSnapshot>>) -> RecordCheck {
        let root = self.items_file.data_folder.root().clone();
        let path = self.record_path();
        let snapshot = selected.cloned();
        Arc::new(move || {
            require_record(&root, &path, snapshot.as_deref())
                .map_err(|error| record_failure(&path, error))
        })
    }

    /// Keep the selection through any wait for the items file. Fail on a
    /// replacement, failed removal or timeout.
    pub(super) async fn remove_items_file(
        &self,
        selected: Option<&Arc<FileSnapshot>>,
        scope: FileRemoval,
    ) -> Result<(), KeychainRefusal> {
        self.within_call_time(
            self.items_file
                .remove_selected(scope, self.record_check(selected)),
        )
        .await?
    }

    /// Create a new record or replace only the one read. Fail on a changed file,
    /// refused publication, failed flush or unconfirmed new identity.
    pub(super) async fn write_record(
        &self,
        previous: Option<&SelectedRecord>,
        value: PlaceRecord,
    ) -> Result<SelectedRecord, KeychainRefusal> {
        let previous = previous.map(|record| Arc::clone(&record.snapshot));
        self.record_work(move |root, path| {
            let bytes = serde_json::to_vec(&value).map_err(io::Error::other)?;
            let published =
                write_and_flush_swept(root.held()?, path, &bytes, RECORD_FILE_MODE, || {
                    if let Some(previous) = &previous {
                        require_record(root, path, Some(previous))?;
                        Ok(RegularFileChange::Replace)
                    } else {
                        Ok(RegularFileChange::Create)
                    }
                })
                .map_err(io::Error::other)?
                .ok_or(io::ErrorKind::InvalidData)?;
            let snapshot = read_snapshot(root, path)?.ok_or(io::ErrorKind::NotFound)?;
            if open_file_identity(snapshot.file())? != open_file_identity(&published)?
                || snapshot.bytes != bytes
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(SelectedRecord { value, snapshot })
        })
        .await?
        .map_err(|error| record_failure(&self.record_path(), error))
    }

    /// Remove only the selection made before the erase or relink. Fail on a
    /// replacement or an unexpected occupant of an absent record's name.
    pub(super) async fn remove_record(
        &self,
        previous: Option<Arc<FileSnapshot>>,
    ) -> Result<(), KeychainRefusal> {
        self.record_work(move |root, path| {
            let parent = root.held()?;
            let Some(previous) = previous else {
                require_record(root, path, None)?;
                return parent.flush(root.path());
            };
            if !parent.remove_swept_file_while(
                root.path(),
                Path::new(SECRETS_PLACE_RECORD_FILE_NAME),
                previous.file(),
                || {
                    require_record(root, path, Some(&previous))?;
                    Ok(true)
                },
            )? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            parent.flush(root.path())
        })
        .await?
        .map_err(|error| record_failure(&self.record_path(), error))
    }
}

/// A place's keychain of one service, or the refusal of a place this machine does not offer.
type PlaceKeychain<'place> =
    dyn Fn(KeychainService) -> Result<Box<dyn StoredItems>, KeychainRefusal> + Sync + 'place;

// Keep the attempt before asking for a write. A failed flush, a late answer
// or a failed read-back may still leave a complete copy at the destination.
struct CopiedItem {
    service: KeychainService,
    account: String,
    value: SecretString,
    receipt: oneshot::Receiver<CopyResult>,
}

impl CopiedItem {
    // A matching earlier item needs no copy and never belongs to rollback.
    // Never replace an occupant with a different value.
    async fn present(&self, store: &dyn StoredItems) -> Result<bool, KeychainRefusal> {
        let current = store.read(&self.account).await?;
        if current.is_some() && !holds_value(current.as_ref(), &self.value) {
            return Err(item_changed());
        }
        Ok(current.is_some())
    }

    // The store compares the value inside its turn, under the same lock as deletion.
    async fn remove(
        &self,
        store: &dyn StoredItems,
        check: &RecordCheck,
    ) -> Result<(), KeychainRefusal> {
        if !tracked_removal(|absent| {
            store.remove_confirming(
                &self.account,
                Some((&self.value, Arc::clone(check))),
                absent,
            )
        })
        .await?
        {
            return Err(item_changed());
        }
        Ok(())
    }
}

/// Refuse a move when the selected item cannot be confirmed.
pub(super) fn item_changed() -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        "a stored item changed during the move",
    )
}

// How far a move got: the items copied to the destination,
// and how many of the copied items, in the order they were copied, had their delete from the
// source begun, which may have taken effect even when it was refused.
#[derive(Default)]
struct MoveProgress {
    copied: Vec<CopiedItem>,
    removes_begun: usize,
}

/// Record the direction before either transfer. A new move may roll back
/// only while the marker still matches and provider rollback is confirmed.
/// Leave a resumed or uncertain move for the next startup.
pub(super) async fn move_items(
    items: &SecretItems,
    selected: &mut Option<SelectedRecord>,
    direction: SecretsMoveDestination,
    requested: SecretsMoveDestination,
    from: &PlaceKeychain<'_>,
    to: &PlaceKeychain<'_>,
    providers: &mut Option<&mut dyn ProviderMove>,
) -> Result<(), MoveRefusal> {
    let start = selected.as_ref().map(|record| record.value);
    let resumed = start.and_then(PlaceRecord::moving_to).is_some();
    let destination = pair_place(direction);
    if !resumed {
        let source = move_source(selected.as_ref());
        let moving = PlaceRecord::moving(source, destination)
            .map_err(|error| MoveRefusal::Unchanged(unreadable(&items.record_path(), error)))?;
        match items.write_record(selected.as_ref(), moving).await {
            Ok(record) => *selected = Some(record),
            Err(refusal) => {
                // A failed flush or timeout may still have published the direction.
                let prior = selected.as_ref().map(|record| &record.snapshot);
                return if items.verify_record(prior).await.is_ok() {
                    Err(MoveRefusal::Unchanged(refusal))
                } else {
                    Err(MoveRefusal::Unresolved(refusal))
                };
            }
        }
    }
    let moving = selected.as_ref().expect("the move has a direction");
    let check = items.record_check(Some(&moving.snapshot));
    let mut progress = MoveProgress::default();
    let transfer = async {
        if let Some(provider) = providers.as_deref_mut() {
            provider
                .transfer(direction, resumed, Arc::clone(&check))
                .await?;
        }
        copy_and_delete(items, moving, from, to, &mut progress, &check)
            .await
            .map_err(MoveRefusal::Unchanged)?;
        // Finish a prior direction before allowing the requested registration.
        if direction == requested
            && let Some(provider) = providers.as_deref_mut()
        {
            items
                .verify_record(Some(&moving.snapshot))
                .await
                .map_err(MoveRefusal::Unresolved)?;
            provider
                .confirm(direction, resumed, Arc::clone(&check))
                .await?;
        }
        Ok::<(), MoveRefusal>(())
    }
    .await;

    let Err(failure) = transfer else {
        // Once accepted, a lost answer to the final publication cannot authorize
        // reversing a committed registration or a previously interrupted move.
        *selected = Some(
            items
                .write_record(Some(moving), PlaceRecord::settled(destination))
                .await
                .map_err(MoveRefusal::Unresolved)?,
        );
        return Ok(());
    };
    let refusal = match failure {
        MoveRefusal::Unchanged(refusal) if !resumed => refusal,
        MoveRefusal::Unchanged(refusal) | MoveRefusal::Unresolved(refusal) => {
            return Err(MoveRefusal::Unresolved(refusal));
        }
    };
    let reverse = async {
        items.verify_record(Some(&moving.snapshot)).await?;
        if let Some(provider) = providers.as_deref_mut() {
            provider.rollback(Arc::clone(&check)).await?;
        }
        Ok::<(), KeychainRefusal>(())
    }
    .await;
    if let Err(failure) = reverse {
        return Err(MoveRefusal::Unresolved(name_put_back_failures(
            refusal,
            &[failure],
        )));
    }
    let mut failures = put_back(from, to, &mut progress, &check).await;
    if failures.is_empty() {
        let restored = match start {
            Some(value) => items.write_record(Some(moving), value).await.map(Some),
            None => items
                .remove_record(Some(Arc::clone(&moving.snapshot)))
                .await
                .map(|()| None),
        };
        match restored {
            Ok(original) => {
                *selected = original;
                return Err(MoveRefusal::Unchanged(refusal));
            }
            Err(failure) => failures.push(failure),
        }
    }
    Err(MoveRefusal::Unresolved(name_put_back_failures(
        refusal, &failures,
    )))
}

// Copy every item in the recorded direction, then delete each from its source.
// Keep each receipt for rollback, including a write whose answer may arrive late.
async fn copy_and_delete(
    items: &SecretItems,
    selected: &SelectedRecord,
    from: &PlaceKeychain<'_>,
    to: &PlaceKeychain<'_>,
    progress: &mut MoveProgress,
    check: &RecordCheck,
) -> Result<(), KeychainRefusal> {
    let services = KeychainService::ALL
        .into_iter()
        .filter(|service| service.is_moved());
    for service in services.clone() {
        let source = from(service)?;
        let target = to(service)?;
        for account in source.accounts().await? {
            // A listed account with no value holds nothing to move.
            let Some(value) = source.read(&account).await? else {
                continue;
            };
            let (notify, receipt) = oneshot::channel();
            progress.copied.push(CopiedItem {
                service,
                account,
                value,
                receipt,
            });
            let item = progress
                .copied
                .last_mut()
                .expect("the copy was just registered");
            target
                .write_held(
                    &item.account,
                    &item.value,
                    ItemWrite::Copy(Arc::clone(check), Some(notify)),
                )
                .await?;
            if !item.present(target.as_ref()).await? {
                return Err(item_changed());
            }
        }
    }
    for item in &progress.copied {
        let source = from(item.service)?;
        if !item.present(to(item.service)?.as_ref()).await? {
            return Err(item_changed());
        }
        progress.removes_begun += 1;
        item.remove(source.as_ref(), check).await?;
    }
    // A failed check cleanup can leave a probe-only file. Refuse any other
    // contents under the same selection and file hold used for removal.
    if selected.value.place() == SecretsPlace::LoggedOutServiceFile {
        items
            .remove_items_file(Some(&selected.snapshot), FileRemoval::Probes)
            .await?;
    } else {
        for service in services {
            let source = from(service)?;
            for account in source.accounts().await? {
                if source.read(&account).await?.is_some() {
                    return Err(item_changed());
                }
            }
        }
    }
    Ok(())
}

// Restore every source whose deletion began. A failed restore leaves the
// verified destination copy in place. Remove only copies this move published.
async fn put_back(
    from: &PlaceKeychain<'_>,
    to: &PlaceKeychain<'_>,
    progress: &mut MoveProgress,
    check: &RecordCheck,
) -> Vec<KeychainRefusal> {
    let mut failures = Vec::new();
    for (index, item) in progress.copied.iter_mut().enumerate() {
        let restore = async {
            let source = from(item.service)?;
            if index < progress.removes_begun {
                // A restore has no rollback of its own. Preserve any equal
                // occupant and refuse any changed one in the writing turn.
                source
                    .write_held(
                        &item.account,
                        &item.value,
                        ItemWrite::Copy(Arc::clone(check), None),
                    )
                    .await?;
            }
            if !item.present(source.as_ref()).await? {
                return Err(item_changed());
            }
            let target = to(item.service)?;
            // This read takes its turn behind a write that outlived our wait.
            let current = target.read(&item.account).await?;
            match item.receipt.try_recv() {
                Ok(CopyResult::Occupied) => {}
                Ok(CopyResult::Created) => {
                    if !holds_value(current.as_ref(), &item.value) {
                        return Err(item_changed());
                    }
                    item.remove(target.as_ref(), check).await?;
                }
                Err(oneshot::error::TryRecvError::Closed) if current.is_none() => {}
                // A failed split write may leave pieces even without a head.
                // An unconfirmed occupant never grants permission to delete it.
                Ok(CopyResult::UnconfirmedPieces) | Err(_) => {
                    return Err(KeychainRefusal::new(
                        KeychainRefusalCause::Unavailable,
                        "the move could not confirm whether a copy remains",
                    ));
                }
            }
            Ok::<(), KeychainRefusal>(())
        };
        failures.extend(restore.await.err());
    }
    failures
}

// `refusal` with each of `failures`, the put-back's failed steps, named beside its reason.
fn name_put_back_failures(
    mut refusal: KeychainRefusal,
    failures: &[KeychainRefusal],
) -> KeychainRefusal {
    let named: Vec<String> = failures
        .iter()
        .map(|failure| describe_error(failure))
        .collect();
    refusal.reason = format!(
        "{}; the move could not be put back whole: {}",
        refusal.reason,
        named.join("; ")
    )
    .into();
    refusal
}

// The refusal for a record that cannot be read, naming the file.
fn unreadable(
    path: &Path,
    failure: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        format!(
            "{} cannot be read, so where the secrets are is not known and it is left as it is",
            path.display()
        ),
    )
    .with_failure(failure)
}

// The refusal for a record that cannot be written or removed.
fn record_failure(
    path: &Path,
    failure: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> KeychainRefusal {
    KeychainRefusal::new(
        KeychainRefusalCause::Unavailable,
        format!("{} could not be written or removed", path.display()),
    )
    .with_failure(failure)
}

#[cfg(test)]
mod tests;

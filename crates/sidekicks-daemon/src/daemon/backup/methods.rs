//! The backup methods on Settings › Runtime: where the backups stand, and `Back up now`, which
//! queues a run at once whether `Back up automatically` is on or off and joins a run already
//! queued, or running and not yet copying.

use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::daemon::backup::{
    BackupFolder, BackupListEntry, BackupLocation, DaemonBackupRead, DaemonBackupReadResponse,
    DaemonBackupStart, DaemonBackupSubscribe, OfflineBackupListing,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_platforms::{HeldFolder, PathRules, entry_identity, read_volume_identity, real_path};
use sidekicks_recovery::database_file::newest_backup::BackupOrder;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::scheduler::Scheduler;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::daemon::backup::run::{
    BackupFolderSelection, BackupTrigger, Backups, FOLDER_ENTRY_LIMIT, read_backups,
};

// Leave room for another window or a newly selected drive even when an earlier read hangs.
// Each worker holds its permit until it actually returns, including after a cancellation.
static LISTINGS: Semaphore = Semaphore::const_new(4);

/// What the backup methods read and run through.
pub(crate) struct BackupMethodsDeps {
    /// The service's backups.
    pub(crate) backups: Arc<Backups>,
    /// The scheduler `Back up now` queues its run on.
    pub(crate) scheduler: Arc<Scheduler>,
}

/// Registers the backup reads, notifications and manual start. Fails on duplicate registration.
pub(crate) fn register_backup_methods(
    registry: &mut MethodRegistryBuilder,
    deps: BackupMethodsDeps,
) -> Result<(), RegistrationError> {
    let deps = Arc::new(deps);
    let reading = Arc::clone(&deps);
    registry.register::<DaemonBackupRead, _>(
        move |_: EmptyPayload, _context: HandlerContext| {
            let backups = Arc::clone(&reading.backups);
            async move { read_backup_standing(&backups).await }.boxed()
        },
    )?;
    let following = Arc::clone(&deps.backups);
    registry.register_subscription::<DaemonBackupSubscribe, _>(
        move |_: EmptyPayload, _context: HandlerContext, subscription_id: SubscriptionId| {
            let backups = Arc::clone(&following);
            async move {
                let feed =
                    LatestValueFeed::open(|outlet| async move { Ok(backups.follow(outlet)) })
                        .await?;
                let feed: Box<dyn Feed<Emission = EmptyPayload>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    registry.register::<DaemonBackupStart, _>(move |_: EmptyPayload, _context: HandlerContext| {
        let deps = Arc::clone(&deps);
        async move {
            deps.backups
                .request(&deps.scheduler, BackupTrigger::Now)
                .map_err(|failure| HandlerError::Internal(Box::new(failure)))?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })
}

// Read the recorded run even when the same fault that stopped the backup
// prevents reading the folder setting or listing it now.
async fn read_backup_standing(backups: &Backups) -> Result<DaemonBackupReadResponse, HandlerError> {
    let last_run = backups
        .read_last_run()
        .await
        .map_err(|failure| HandlerError::Internal(Box::new(failure)))?;
    let location = match read_folder(backups).await {
        Ok(listing) => BackupLocation::Available { listing },
        Err(failure) => {
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                "the current backup folder could not be read"
            );
            BackupLocation::Unavailable { listing: None }
        }
    };
    Ok(DaemonBackupReadResponse { location, last_run })
}

async fn read_folder(backups: &Backups) -> Result<BackupFolder, HandlerError> {
    let selection = backups.folder().await?;
    let data = backups.data_folder();
    list_backups(selection, move |listing, existing, stop| {
        let (total_bytes, folder_on_service_disk) = match existing {
            Some(folder) => {
                let total = folder_bytes(folder, stop)?;
                let identity = read_volume_identity(&real_path(folder)?)?;
                (total, identity == read_volume_identity(&real_path(&data)?)?)
            }
            // The implicit default sits directly under the service data folder.
            None => (SafeInt::ZERO, true),
        };
        Ok(BackupFolder {
            folder: listing.folder,
            folder_on_service_disk,
            total_bytes,
            backups: listing.backups,
        })
    })
    .await
    .map_err(|failure| HandlerError::Internal(Box::new(failure)))
}

/// Lists the selected folder newest first within one read deadline. The live read also measures
/// the same folder before releasing it. A missing default is empty only when its parent is there.
pub(super) async fn list_backups<T: Send + 'static>(
    selection: BackupFolderSelection,
    finish: impl FnOnce(OfflineBackupListing, Option<&Path>, &CancellationToken) -> io::Result<T>
    + Send
    + 'static,
) -> io::Result<T> {
    let room = LISTINGS.try_acquire().map_err(io::Error::other)?;
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    read_within_ceiling(&selection.path, move |folder| {
        let _room = room;
        if stop.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let path = folder.to_string_lossy();
        if !PathRules::NATIVE.is_absolute(&path) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut listing = OfflineBackupListing {
            folder: FilesystemPath::new(path.into_owned()).map_err(io::Error::other)?,
            backups: Vec::new(),
        };
        match entry_identity(folder) {
            Ok(entry) if entry.is_folder => {}
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(error) if selection.is_default && error.kind() == io::ErrorKind::NotFound => {
                let parent = folder.parent().ok_or(io::ErrorKind::NotADirectory)?;
                if !entry_identity(parent)?.is_folder {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                return finish(listing, None, &stop);
            }
            Err(error) => return Err(error),
        }
        let held = HeldFolder::open(folder)?;
        held.require_named_entry(folder)?;
        let mut listed = read_backups(folder, Some(&stop))?;
        listed.sort_by_cached_key(|(_, manifest)| std::cmp::Reverse(BackupOrder::of(manifest)));
        listing.backups = listed
            .into_iter()
            .map(|(_, manifest)| BackupListEntry {
                backup_id: manifest.backup_id,
                taken_at: manifest.taken_at,
                total_bytes: manifest.total_bytes,
                app_version: manifest.app_version,
                computer_name: manifest.computer_name,
            })
            .collect();
        // Reserve space for the recorded run, measured size and transport envelope.
        if json_utf8_byte_length(&listing).map_err(io::Error::other)?
            > MAX_MESSAGE_BYTES - 128 * 1024
        {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let result = finish(listing, Some(folder), &stop)?;
        held.require_named_entry(folder)?;
        Ok(result)
    })
    .await
}

// Keep one open iterator per level. A smaller open-file limit would make WalkDir buffer
// the rest of a wide directory in memory. Never return a partial count for an incomplete walk.
fn folder_bytes(folder: &Path, stop: &CancellationToken) -> io::Result<SafeInt<0>> {
    const DEPTH_LIMIT: usize = 128;
    let mut total = SafeInt::ZERO;
    let walk = WalkDir::new(folder)
        .follow_root_links(false)
        .max_open(DEPTH_LIMIT + 1);
    for (index, entry) in walk.into_iter().enumerate() {
        if stop.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let entry = entry?;
        if index >= FOLDER_ENTRY_LIMIT || entry.depth() >= DEPTH_LIMIT {
            return Err(io::Error::other(
                "the backup folder is too large to measure",
            ));
        }
        if entry.file_type().is_dir() && !entry_identity(entry.path())?.is_folder {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if entry.file_type().is_file() {
            let size = entry.metadata().map_err(io::Error::from)?.len();
            total = total
                .get()
                .checked_add(size)
                .and_then(SafeInt::new)
                .ok_or(io::ErrorKind::FileTooLarge)?;
        }
    }
    Ok(total)
}

//! Backups of what the person would lose with the disk: reading where they stand, starting one
//! now, the events a run records, and each backup's manifest.
//!
//! A restore replaces the service's own store, so it runs with the service stopped and reads each
//! manifest straight from the folder; that is why the manifest's shape is a contract. A backup is
//! a plain copy that holds no key, so any computer can restore it.

use std::io;
use std::path::Path;

use garde::Validate as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::ERROR_MESSAGE_MAX_LEN;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::free_form_string::FilesystemPath;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::place::DistroName;
use crate::release_manifest::{ReleaseVersion, Sha256Hex};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::Never;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::{FreeFormText, branded_free_form_text};

/// The manifest's file name, beside each backup's database copy.
pub const BACKUP_MANIFEST_FILE_NAME: &str = "manifest.json";

/// A manifest holds only labels, versions, an instant, a size and distribution names.
pub const BACKUP_MANIFEST_MAX_BYTES: usize = 1024 * 1024;

/// The database copy's file name inside each backup's folder, beside its manifest; a backup's
/// writer, its restore and the daemon's repair of a damaged store all read it there.
pub const BACKUP_DATABASE_FILE_NAME: &str = "daemon.db";

/// The source home in each generation, used to relocate stored paths on another computer.
pub const BACKUP_HOME_FILE_NAME: &str = "home.json";

ts_constants! {
    /// The default folder for backups inside the service's data folder.
    pub const BACKUP_DEFAULT_FOLDER_NAME: &str = "backups";
    /// Lists the configured backups or those in a chosen folder without opening the database.
    pub const DATABASE_BACKUPS_MODE: [&str; 2] = ["database", "backups"];
    /// Restores one backup folder, or one id within a backups folder, with the service stopped.
    pub const DATABASE_RESTORE_MODE: [&str; 2] = ["database", "restore"];
    /// Inspect a CLI generation before asking for confirmation.
    pub const RESTORE_SELECT: &str = "select";
    /// Verify a listed generation before stopping the service.
    pub const RESTORE_CHECK: &str = "check";
    /// Apply the selected backup under the data-folder lock.
    pub const RESTORE_APPLY: &str = "apply";
    /// Read the committed event after a lost reply.
    pub const RESTORE_RECEIPT: &str = "receipt";
    /// The restore result for a part kept because its distribution is missing.
    pub const BACKUP_MISSING_DISTRIBUTION_MESSAGE: &str =
        "Restored, except {sessions} in {distro}, which is not on this computer.";
    /// The longest backup id or computer name accepted, in code points.
    pub const BACKUP_LABEL_MAX_LEN: usize = 256;
}

branded_free_form_text! {
    /// One backup's id, minted by the service when it writes the backup. Opaque to every client.
    pub struct BackupId(BACKUP_LABEL_MAX_LEN);
}

/// What a backup records about itself: when it was taken, the app and service versions that wrote
/// it, its size and the computer that wrote it. On a Windows computer it also names each WSL 2
/// distribution whose part it holds, so a restore writes each part back into the distribution of
/// that name and keeps a part whose distribution is not on the computer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BackupManifest {
    /// The backup.
    pub backup_id: BackupId,
    /// When it was taken.
    #[garde(dive)]
    pub taken_at: WireInstant,
    /// The app version that wrote it.
    pub app_version: ReleaseVersion,
    /// The service version that wrote it.
    pub service_version: ReleaseVersion,
    /// Its size in bytes.
    pub total_bytes: SafeInt<0>,
    /// The computer that wrote it.
    pub computer_name: FreeFormText<BACKUP_LABEL_MAX_LEN>,
    /// The WSL 2 distributions whose parts it holds, by name; absent where it holds none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UniqueList<DistroName, 1, { usize::MAX }>")]
    #[garde(dive)]
    pub distribution_parts: Option<UniqueList<DistroName, 1, { usize::MAX }>>,
}

/// Why a backup's manifest could not be read.
#[derive(Debug, thiserror::Error)]
pub enum BackupManifestError {
    /// The file system refused the read.
    #[error("the backup's manifest could not be read")]
    Read(#[source] io::Error),
    /// An oversized file, a link, a directory or a special file is not a manifest.
    #[error("the backup's manifest must be a regular file within its size limit")]
    InvalidFile(#[source] io::Error),
    /// The manifest is not JSON, or not a manifest.
    #[error("the backup's manifest does not parse")]
    Parse(#[source] serde_json::Error),
    /// The manifest breaks a manifest's rules.
    #[error("the backup's manifest breaks a manifest's rules")]
    Check(#[source] garde::Report),
}

/// Read and check one manifest using the caller's bounded regular-file reader.
/// A missing manifest is absent. An invalid candidate can be passed over during a scan,
/// but an incomplete scan (including exhaustion of a shared budget) must fail.
pub fn read_backup_manifest(
    backup_path: &Path,
    read: impl FnOnce(&Path, usize) -> io::Result<Option<Vec<u8>>>,
) -> Result<Option<BackupManifest>, BackupManifestError> {
    let path = backup_path.join(BACKUP_MANIFEST_FILE_NAME);
    let bytes = match read(&path, BACKUP_MANIFEST_MAX_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::FileTooLarge
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::IsADirectory
            ) =>
        {
            return Err(BackupManifestError::InvalidFile(error));
        }
        Err(error) => return Err(BackupManifestError::Read(error)),
    };
    let manifest: BackupManifest =
        serde_json::from_slice(&bytes).map_err(BackupManifestError::Parse)?;
    manifest.validate().map_err(BackupManifestError::Check)?;
    Ok(Some(manifest))
}

/// One backup in the folder, as `Restore…` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BackupListEntry {
    /// Binds confirmation to this generation, its manifest, parent and shared mirror.
    pub source: Sha256Hex,
    /// The backup.
    pub backup_id: BackupId,
    /// When it was taken.
    #[garde(dive)]
    pub taken_at: WireInstant,
    /// Its size in bytes.
    pub total_bytes: SafeInt<0>,
    /// The app version that wrote it.
    pub app_version: ReleaseVersion,
    /// The computer that wrote it.
    pub computer_name: FreeFormText<BACKUP_LABEL_MAX_LEN>,
}

/// The backups available to restore even when the service cannot open the database.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OfflineBackupListing {
    /// The chosen folder or the default.
    pub folder: FilesystemPath,
    /// The backups whose manifests could be read, newest first.
    pub backups: Vec<BackupListEntry>,
}

// A run's event id distinguishes repeat outcomes even when the wall clock
// repeats a millisecond. Only a completed run selects a backup in the list.
macro_rules! backup_run {
    ($($(#[doc = $doc:literal])+ $arm:ident { $($fields:tt)* },)+) => {
        /// How the last run ended. A failed run keeps the backups already there.
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(
            tag = "outcome",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        #[garde(allow_unvalidated)]
        pub enum BackupLastRun {$(
            $(#[doc = $doc])+
            $arm {
                /// The recorded event for this particular run.
                event_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
                /// When it ended.
                #[garde(dive)]
                finished_at: WireInstant,
                $($fields)*
            },
        )+}
    };
}

backup_run! {
    /// The run wrote a backup.
    Completed {
        /// The generation written by this run, even after a clock change.
        backup_id: BackupId,
        /// Its recorded size, even if the selected folder has changed.
        total_bytes: SafeInt<0>,
        /// Only a failed run has a reason.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        message: Option<Never>,
    },
    /// The run did not finish.
    Failed {
        /// The cause, in the service's own words.
        message: FreeFormText<ERROR_MESSAGE_MAX_LEN>,
        /// No size was recorded.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        total_bytes: Option<Never>,
        /// A failed run selects no generation.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        backup_id: Option<Never>,
    },
}

/// The selected folder and everything available to restore there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct BackupFolder {
    /// The folder.
    pub folder: FilesystemPath,
    /// Whether the folder sits on the service's own disk.
    pub folder_on_service_disk: bool,
    /// The folder's total size in bytes.
    pub total_bytes: SafeInt<0>,
    /// Every backup in the folder, newest first.
    #[garde(dive)]
    pub backups: Vec<BackupListEntry>,
}

/// Whether the selected folder can be listed now, independent of how a previous run ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "status", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum BackupLocation {
    /// The folder is readable, including when it has no backups.
    Available {
        /// The measured contents.
        #[garde(dive)]
        listing: BackupFolder,
    },
    /// The folder setting or the listing could not be read.
    Unavailable {
        /// No list is safe to use.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        listing: Option<Never>,
    },
}

/// The current folder and the last recorded run. A folder read failure leaves
/// the run's outcome available, including a failure to read the settings file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonBackupReadResponse {
    /// Whether a backup can be selected from the configured folder.
    #[garde(dive)]
    pub location: BackupLocation,
    /// The last run, or `null` before the first.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<BackupLastRun>")]
    #[garde(dive)]
    pub last_run: Option<BackupLastRun>,
}

/// `daemon.backup.completed`: a run wrote a backup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonBackupCompletedPayload {
    /// The backup.
    pub backup_id: BackupId,
    /// Its size in bytes.
    pub total_bytes: SafeInt<0>,
}

/// `daemon.backup.failed`: a run did not finish, in the service's own words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonBackupFailedPayload {
    /// The cause.
    pub message: FreeFormText<ERROR_MESSAGE_MAX_LEN>,
}

/// One WSL 2 distribution's part a restore kept in the backup, because no distribution of that
/// name is on this computer, with how many sessions it holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupKeptDistributionPart {
    /// The distribution, by name.
    pub distro: DistroName,
    /// How many sessions the part holds.
    pub session_count: SafeInt<0>,
}

impl ListKey for BackupKeptDistributionPart {
    type Key = DistroName;
    const KEY_MEMBER: Option<&'static str> = Some("distro");

    fn list_key(&self) -> DistroName {
        self.distro.clone()
    }

    // It carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// `daemon.backup.restored`: the service started again from a backup, naming each distribution part
/// it kept in the backup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonBackupRestoredPayload {
    /// The backup.
    pub backup_id: BackupId,
    /// The distribution parts kept in the backup; absent where every part was written back.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UniqueList<BackupKeptDistributionPart, 1, { usize::MAX }>")]
    #[garde(dive)]
    pub kept_distribution_parts: Option<UniqueList<BackupKeptDistributionPart, 1, { usize::MAX }>>,
}

methods! {
    /// The backup methods. A run started now reports its end through the `daemon.backup.*` events.
    pub const DAEMON_BACKUP_METHOD_DESCRIPTORS = [
        /// Reads where the backups stand.
        DaemonBackupRead = query "daemon.backup.read" {
            mutating: false,
            params: EmptyPayload,
            result: DaemonBackupReadResponse,
            refusals: [],
        },
        /// Signals on opening and when a run ends, so the list is read only when it changes.
        DaemonBackupSubscribe = subscription "daemon.backup.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: EmptyPayload,
            refusals: [],
        },
        /// Accepts a request for a new or queued run. The response acknowledges scheduling only.
        DaemonBackupStart = mutation "daemon.backup.start" {
            mutating: true,
            params: EmptyPayload,
            result: EmptyPayload,
            refusals: [],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "daemon/backup",
    doc: "Backups of what the person would lose with the disk: where they stand, starting one now, \
          the events a run records, and each backup's manifest.",
    definitions: &[
        Definition::read::<BackupId>(),
        Definition::read::<BackupManifest>(),
        Definition::read::<BackupListEntry>().checked(),
        Definition::sent::<OfflineBackupListing>(),
        Definition::read::<BackupLastRun>(),
        Definition::read::<BackupFolder>(),
        Definition::read::<BackupLocation>(),
        Definition::read::<DaemonBackupReadResponse>(),
        Definition::read::<DaemonBackupCompletedPayload>(),
        Definition::read::<DaemonBackupFailedPayload>(),
        Definition::read::<BackupKeptDistributionPart>(),
        Definition::read::<DaemonBackupRestoredPayload>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&DAEMON_BACKUP_METHOD_DESCRIPTORS],
};

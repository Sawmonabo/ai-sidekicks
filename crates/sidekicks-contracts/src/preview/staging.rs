//! Files a Preview page saves or takes, staged on the machine: the folder main writes a relayed
//! download into, main's report of that download, and the parts in which a staged file crosses
//! between the daemon, main and another device.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::preview::page::PreviewPageId;
use crate::preview::screencast::PreviewInputMessageId;
use crate::wire::attachment::Bytes;
use crate::wire::integer::SafeInt;
use crate::wire::text::{BoundedText, branded_text};

/// The most bytes one part of a staged file carries, the size of a shared port's buffer, so a part
/// never holds a shell's typing on the same channel behind a message near the attachment cap.
pub const PREVIEW_FILE_PART_MAX_BYTES: usize = 256 * 1024;

/// One part of a staged file: at most [`PREVIEW_FILE_PART_MAX_BYTES`].
pub type PreviewFilePart = Bytes<0, PREVIEW_FILE_PART_MAX_BYTES>;

/// The free space, in bytes, staging keeps on the staging folder's volume: a download or a write
/// that would leave less is canceled, by main on the desktop host and by the daemon on the headless
/// host, and the device whose save it was is told `saveCanceled`.
pub const PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The longest save id the daemon mints.
pub const PREVIEW_SAVE_ID_MAX_LEN: usize = 256;

branded_text! {
    /// The daemon's handle for one file a page saved for a device, which the device acknowledges
    /// once it has written the file.
    pub struct PreviewSaveId(1..=PREVIEW_SAVE_ID_MAX_LEN);
}

/// The longest staged-file id main or the daemon mints.
pub const PREVIEW_STAGED_FILE_ID_MAX_LEN: usize = 256;

branded_text! {
    /// A random id naming one file staged in a folder: a download main wrote, or a file the
    /// daemon sets or drops on a page. It is never a path.
    pub struct PreviewStagedFileId(1..=PREVIEW_STAGED_FILE_ID_MAX_LEN);
}

/// A staged file's own name, already cleaned.
pub type PreviewFileName = BoundedText<1, FILE_PATH_MAX_LEN>;

/// The folder main writes a relayed download into, read once per connection: the daemon's own
/// staging folder, which it reads itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageStagingFolderReadResponse {
    /// The folder.
    pub folder: FilesystemPath,
}

/// Main reports the start and exactly one terminal state of the same download.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PreviewDownloadState {
    /// Main has paused this item while the daemon records the initiating input.
    Started,
    /// Every byte was written.
    Completed,
    /// The download was canceled; the wire carries Electron's British spelling of the word.
    #[serde(rename = "cancelled")]
    Canceled,
    /// The download broke off.
    Interrupted,
    /// Main canceled it because it would leave less than
    /// [`PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES`] free; the daemon tells the device that owns it
    /// `saveCanceled`.
    LowDiskSpace,
}

/// A download a relayed input owns, which main wrote to `<staging folder>/<fileId>` and reports
/// before it resumes and once it is done in any state. The daemon resolves `fileId` inside its folder itself and refuses
/// one main did not mint with `preview.filePathRefused`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageDownloadReportRequest {
    /// The page.
    pub page_id: PreviewPageId,
    /// The last relayed input, absent when a local press overlapped it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewInputMessageId")]
    pub message_id: Option<PreviewInputMessageId>,
    /// The id main minted for the download.
    pub file_id: PreviewStagedFileId,
    /// The item's own name, which Chromium has already cleaned.
    pub file_name: PreviewFileName,
    /// The state it ended in.
    pub state: PreviewDownloadState,
}

/// What the daemon did with a reported download.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PreviewDownloadVerdict {
    /// The daemon registered the start or accepted the completed file for its owner.
    Accepted,
    /// The transfer was not admitted, did not complete, or its page had gone away.
    Refused,
}

/// The daemon's answer to a download report.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageDownloadReportResponse {
    /// What it did.
    pub verdict: PreviewDownloadVerdict,
}

/// One part of a staged file and whether it is the last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewSaveReadResponse {
    /// The part's bytes.
    pub part: PreviewFilePart,
    /// Whether the file ends with this part.
    pub is_last_part: bool,
}

/// A desktop app reaching another machine reads one part of a save its own daemon kept for it, from
/// `offset`, once the system save dialog has a path, so no part crosses the renderer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewSaveReadRequest {
    /// The save.
    pub save_id: PreviewSaveId,
    /// The byte the part starts at.
    pub offset: SafeInt<0>,
}

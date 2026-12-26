//! Review addresses files by their order in one immutable comparison.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::DiffFile;
use crate::agent::definition::{AgentAccentHue, AgentDefinitionId, AgentId};
use crate::agent::tree::ChildHandle;
use crate::free_form_string::FilesystemPath;
use crate::git::shared::GitShortObjectId;
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::jsonrpc::streaming::SubscriptionId;
use crate::provider::id::ProviderId;
use crate::repo::git_reads::{GitObjectId, ReviewCheckout, ReviewFileOffer};
use crate::session::id::SessionId;
use crate::wire::attachment::Bytes;
use crate::wire::instant::WireInstant;
use crate::wire::integer::{BoundedInt, SafeInt, count_bound};
use crate::wire::text::NonEmptyText;
use crate::workflow::definition::document::WorkflowNodeId;

crate::typescript::ts_constants! {
    /// Maximum checkpoints read into one active band at a time.
    pub const DIFF_BAND_BLOCKS: usize = 128;
    /// File metadata read together for a viewport. The byte limit can shorten the page.
    pub const DIFF_FILE_GROUP: usize = 64;
}

/// The workflow step that changed a file, named as the run's pinned version names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiffFileStep {
    /// The step's node.
    pub node_id: WorkflowNodeId,
    /// Its name.
    pub node_name: NonEmptyText,
}

/// A commit trailer resolved to a run in this repository's mount lineage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum DiffCommitAgent {
    /// The session lead or an independently dispatched agent.
    Run {
        /// The agent.
        agent_id: AgentId,
        /// Its name.
        name: NonEmptyText,
        /// The saved definition it started from, where present.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "AgentDefinitionId")]
        definition_id: Option<AgentDefinitionId>,
        /// The hue chosen by that definition when the agent joined its session.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "AgentAccentHue")]
        accent_hue: Option<AgentAccentHue>,
    },
    /// A native helper shares its parent's binding but has a distinct identity.
    ProviderChild {
        /// The provider that started the helper.
        provider_name: ProviderId,
        /// The role the helper started in, where its provider reported one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "NonEmptyText")]
        name: Option<NonEmptyText>,
        /// Only the reviewing session can use its own helper's handle.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ChildHandle")]
        child_handle: Option<ChildHandle>,
    },
}

/// A branch comparison commit. Commits without a resolved maker carry no mark.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DiffCommit {
    /// The commit.
    pub commit_id: GitObjectId,
    /// Its short id.
    pub short_id: GitShortObjectId,
    /// Its subject.
    pub subject: String,
    /// When it landed.
    #[garde(dive)]
    pub landed_at: WireInstant,
    /// The agent whose run made it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DiffCommitAgent")]
    pub agent: Option<DiffCommitAgent>,
}

/// A single path and its half-open layout span. Opening is a separate, checked action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiffCatalogFile {
    /// The selected file without any absolute checkout path.
    pub file: DiffFile,
    /// Whether this file has a checked editor target.
    pub editor: bool,
    /// Whether this row offers a picture read. The actual format is checked on open.
    pub picture: bool,
    /// First global band ordinal.
    pub first_band: SafeInt<0>,
    /// Number of consecutive bands, zero for a file without a text layout.
    pub band_count: SafeInt<0>,
}

/// A zero-based address in the selected comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum GitDiffWindow {
    /// File facts, including the lengths of all text patches.
    Files {
        /// Index of the first file.
        start: SafeInt<0>,
        /// Requested number of consecutive files.
        count: BoundedInt<1, { count_bound(DIFF_FILE_GROUP) }>,
    },
    /// Find an exact changed path without downloading intervening pages.
    Find {
        /// The literal destination or deleted path.
        path: FilesystemPath,
    },
    /// Redeem an editor target only when requested.
    Editor {
        /// Index of the selected file.
        file: SafeInt<0>,
    },
    /// Read the selected picture, one side at a time.
    Picture {
        /// The immutable file ordinal.
        file: SafeInt<0>,
        /// The original when true, the replacement otherwise.
        before: bool,
        /// Remaining preview budget for encoded bytes and decoded pixels.
        budget: SafeInt<0>,
        /// Byte offset on this side.
        offset: SafeInt<0>,
    },
    /// Branch history in the order Git reported.
    Commits {
        /// Index of the first commit.
        start: SafeInt<0>,
    },
    /// Continue a long subject without loading the whole line.
    CommitSubject {
        /// Index of the selected commit.
        commit: SafeInt<0>,
        /// Byte offset in its subject.
        offset: SafeInt<0>,
        /// Requested bytes, also bounded by the page budget.
        length: SafeInt<1>,
    },
    /// Compact summaries in file order.
    Layout {
        /// Global ordinal of the first band.
        start: SafeInt<0>,
    },
    /// Checkpoints for a visible group of hunks or pieces.
    Blocks {
        /// Global ordinal of the first block.
        start: SafeInt<0>,
        /// Requested number of consecutive blocks.
        count: BoundedInt<1, { count_bound(DIFF_BAND_BLOCKS) }>,
    },
    /// The original bytes, which need not end at a line or UTF-8 boundary.
    Patch {
        /// Index of the file.
        file: SafeInt<0>,
        /// Byte offset within the complete unified patch for this file.
        offset: SafeInt<0>,
        /// Maximum number of bytes to return, also limited by the page budget.
        length: SafeInt<1>,
    },
}

/// A page belongs to the connection and session which selected the comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct GitDiffPageRequest {
    /// Session that admitted the read.
    pub session_id: SessionId,
    /// Live subscription that owns the selected bytes.
    pub subscription_id: SubscriptionId,
    /// Where to start.
    pub window: GitDiffWindow,
}

/// Advance by the returned entry or byte count, up to the selected total.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub enum GitDiffPageResponse {
    /// The next file records.
    Files {
        /// Changed paths and their pinned sources.
        #[garde(custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        files: Vec<DiffCatalogFile>,
    },
    /// Membership in this exact selection.
    Find {
        /// Zero-based file ordinal when present.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<0>")]
        file: Option<SafeInt<0>>,
    },
    /// One checked offer. Workflow snapshots cannot return this page.
    Editor {
        /// The selected checkout.
        checkout: ReviewCheckout,
        /// Editor target for the selected file.
        #[serde(rename = "openFile")]
        open_file: ReviewFileOffer,
    },
    /// Part of one verified picture.
    Picture {
        /// Cost of the complete side, including its decoded pixels.
        cost: SafeInt<1>,
        /// Total bytes of this side.
        size: SafeInt<1>,
        /// The next bytes in order.
        data: Bytes<1, PAGE_MAX_BYTES>,
    },
    /// This side would exceed the caller's remaining picture memory.
    PictureTooLarge {},
    /// The next commits.
    Commits {
        /// Commit headers.
        #[garde(dive, custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        commits: Vec<DiffCommit>,
        /// Total byte length if only a prefix of the final subject fit.
        #[serde(
            rename = "subjectBytes",
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<1>")]
        subject_bytes: Option<SafeInt<1>>,
    },
    /// The requested portion of the commit subject.
    CommitSubject {
        /// Unmodified subject bytes.
        data: Bytes<1, PAGE_MAX_BYTES>,
    },
    /// The next summaries, empty only at the end.
    Layout {
        /// Consecutive summaries in file order.
        #[garde(custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        bands: Vec<DiffBand>,
    },
    /// Checkpoints of a visible range.
    Blocks {
        /// Checkpoints in Git order.
        #[garde(custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        blocks: Vec<DiffBlock>,
    },
    /// A nonempty slice of the requested patch.
    Patch {
        /// Unmodified bytes at the requested offset.
        data: Bytes<1, PAGE_MAX_BYTES>,
    },
}

/// A bounded slice of one hunk, in patch order. Adjacent deletion and insertion
/// groups can occupy several slices. A continued line repeats its coordinates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiffBlock {
    /// Ordinal in the selection.
    pub file: SafeInt<0>,
    /// Start in the file's unified patch.
    pub offset: SafeInt<0>,
    /// Bytes of complete prefixed lines or one piece of unprefixed text.
    pub length: SafeInt<1>,
    /// First old-side cursor, also for a pure insertion.
    pub old_start: SafeInt<1>,
    /// First new-side cursor, also for a pure removal.
    pub new_start: SafeInt<1>,
    /// Number of old-side lines.
    pub old_lines: SafeInt<0>,
    /// Number of new-side lines.
    pub new_lines: SafeInt<0>,
    /// Body rows before pairing or continuing long lines.
    pub lines: SafeInt<1>,
    /// Rows after pairing within this block.
    pub split: SafeInt<1>,
    /// Starts a real hunk, possibly after skipped context.
    pub hunk: bool,
    /// The opening lines identify generated code.
    pub generated: bool,
    /// The last line is marked as lacking its terminating newline.
    pub unterminated: bool,
    /// For a piece, its UTF-16 offset in the logical line, starting at zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub column: Option<SafeInt<0>>,
}

/// Coordinates needed to skip a group of complete hunks or a run inside
/// a larger hunk without reading the individual checkpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiffBand {
    /// Zero-based file ordinal.
    pub file: SafeInt<0>,
    /// First global checkpoint ordinal.
    pub start: SafeInt<0>,
    /// Number of checkpoints. A single long line can span multiple pages.
    pub count: SafeInt<1>,
    /// Original zero-based hunk number in the file.
    pub hunk: SafeInt<0>,
    /// Number of distinct hunks.
    pub hunks: SafeInt<1>,
    /// Number of gaps between these hunks, excluding any preceding gap.
    pub gaps: SafeInt<0>,
    /// Original side cursor before this range.
    pub old_start: SafeInt<1>,
    /// Exclusive original side cursor.
    pub old_end: SafeInt<1>,
    /// New side cursor before this range.
    pub new_start: SafeInt<1>,
    /// Exclusive new side cursor.
    pub new_end: SafeInt<1>,
    /// Unified body rows, excluding continuations and gaps.
    pub unified: SafeInt<1>,
    /// Paired body rows before continuations and cross-band replacements.
    pub split: SafeInt<1>,
    /// Fragment counts for a run of long lines. Empty for ordinary blocks.
    pub pieces: Vec<SafeInt<1>>,
    /// The new side identifies generated code.
    pub generated: bool,
    /// The final body line has no terminating newline.
    pub unterminated: bool,
}

//! The marks a person draws on a frozen picture of a page and sends to the session's provider as
//! one attachment.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::color::HexColor;
use crate::jsonrpc::framing::MAX_ONE_ATTACHMENT_BYTES;
use crate::preview::page::{PreviewAddress, PreviewPageId};
use crate::session::draft::SessionAttachmentSummary;
use crate::session::id::SessionId;
use crate::wire::attachment::Bytes;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::number::{NonNegativeNumber, Number};
use crate::wire::text::BoundedText;

/// The longest note a comment or a box carries.
pub const PREVIEW_MARK_NOTE_MAX_LEN: usize = 4096;

/// A point; the member holding it names its unit.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewPoint {
    /// From the left edge.
    pub x: Number,
    /// From the top edge.
    pub y: Number,
}

/// A rectangle on the page, in viewport CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewRect {
    /// Its left edge.
    pub x: Number,
    /// Its top edge.
    pub y: Number,
    /// Its width.
    pub width: NonNegativeNumber,
    /// Its height.
    pub height: NonNegativeNumber,
}

/// The document the desktop captured, or the view the remote picture came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PreviewMarkSource {
    /// The main frame's committed Chromium loader, read before capturing the page.
    Desktop {
        /// Changes even for a reload at the same address.
        loader_id: BoundedText<1, 256>,
    },
    /// A frame already drawn by the device.
    Screencast {
        /// The frame's document and viewport generation.
        view_generation: SafeInt<0>,
    },
}

/// Read hit targets only for the document and viewport the picture shows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewMarkSnapshotRequest {
    /// The session.
    pub session_id: SessionId,
    /// The page.
    pub page_id: PreviewPageId,
    /// Identifies the captured view on that page.
    pub source: PreviewMarkSource,
    /// Scroll origin and visible size in page CSS pixels.
    pub viewport: PreviewRect,
}

/// The picture's committed address and the hit targets held for edits and send.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewMarkSnapshotResponse {
    /// The address at capture, including any committed redirect.
    pub address: PreviewAddress,
    /// The snapshot's generation, which the send of the marks drawn on the frozen picture names.
    pub snapshot_generation: SafeInt<0>,
}

/// A comment's or a box's note.
pub type PreviewMarkNote = BoundedText<1, PREVIEW_MARK_NOTE_MAX_LEN>;

/// One mark on the frozen picture, tagged on `kind`: a numbered comment pin, a numbered box, or an
/// unnumbered freehand stroke. It carries no element: the daemon finds the one it landed on in the
/// snapshot its send names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PreviewMark {
    /// A numbered comment pin.
    Comment {
        /// Its number.
        number: SafeInt<1>,
        /// The person's note; `null` where they wrote none.
        #[serde(deserialize_with = "crate::wire::nullable")]
        #[schemars(with = "crate::wire::NullableSchema<PreviewMarkNote>")]
        note: Option<PreviewMarkNote>,
        /// Where it is pinned, in viewport CSS pixels.
        point: PreviewPoint,
    },
    /// A numbered box.
    Box {
        /// Its number.
        number: SafeInt<1>,
        /// The person's note; `null` where they wrote none.
        #[serde(deserialize_with = "crate::wire::nullable")]
        #[schemars(with = "crate::wire::NullableSchema<PreviewMarkNote>")]
        note: Option<PreviewMarkNote>,
        /// The box.
        rect: PreviewRect,
    },
    /// An unnumbered freehand stroke.
    Stroke {
        /// Its points in viewport CSS pixels, at least one.
        points: BoundedVec<PreviewPoint, 1, { usize::MAX }>,
        /// Its sRGB color.
        color: HexColor,
    },
}

/// Sends the marks on one page to the session's provider: the daemon stages one attachment in
/// the session's composer, the frozen picture with the marks drawn on it, the marks that exist
/// now, each with the element the daemon found for it in the snapshot the send names, the page's
/// address and its width in CSS pixels, and it goes with the ordinary Send. A snapshot the daemon
/// no longer holds is refused with `preview.mark.snapshotNotHeld`. An attachment whose last mark
/// was removed is not sent, so `marks` is never empty.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewMarkSendRequest {
    /// The session.
    pub session_id: SessionId,
    /// The page.
    pub page_id: PreviewPageId,
    /// The frozen picture the marks were drawn on: the page capture on the machine, the
    /// screencast frame on another device. It is never captured again at send, which would not
    /// match the marks.
    pub image: Bytes<1, MAX_ONE_ATTACHMENT_BYTES>,
    /// The page's address.
    pub address: PreviewAddress,
    /// The page's width in CSS pixels when it was frozen.
    pub width: SafeInt<1>,
    /// The snapshot `preview.mark.snapshot` took when the picture froze, which every mark is
    /// resolved against.
    pub snapshot_generation: SafeInt<0>,
    /// The marks.
    pub marks: BoundedVec<PreviewMark, 1, { usize::MAX }>,
}

/// The attachment staged in the session's composer, which reads `<N> marks on <path>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewMarkSendResponse {
    /// The staged attachment.
    pub staged: SessionAttachmentSummary,
}

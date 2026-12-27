//! The Preview page host's link between the daemon and the desktop's main process, over the
//! connection the app dials: main reports each page's debug target, relays its debugger traffic,
//! the sizes it holds, its menus, the input at the machine and its downloads, and carries its site
//! data at quit; the daemon edits a page from a device's menu, reads, writes and clears the page
//! host's cookies and site data, and opens the sign-in page. Two method tables follow, one per
//! direction; main's never joins the daemon's own method map.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::browser::{InstalledChromiumReading, SiteOrigin};
use crate::free_form_string::FILE_PATH_MAX_LEN;
use crate::jsonrpc::refusal::RefusalCode;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::platform::Platform;
use crate::preview::marks::PreviewPoint;
use crate::preview::page::{PreviewAddress, PreviewPageId, PreviewPageRequest};
use crate::preview::screencast::{PreviewInputMessageId, PreviewMenuEdit, PreviewMenuEditResponse};
use crate::preview::staging::{
    PREVIEW_STAGED_FILE_ID_MAX_LEN, PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES, PreviewDownloadState,
    PreviewDownloadVerdict, PreviewPageDownloadReportRequest, PreviewPageDownloadReportResponse,
    PreviewPageStagingFolderReadResponse, PreviewSaveReadRequest, PreviewSaveReadResponse,
    PreviewStagedFileId,
};
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::id::ClientUuid;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::number::Number;
use crate::wire::text::{BoundedText, NonEmptyText, branded_text};

branded_text! {
    /// A debug-protocol target id: the target behind one page's view.
    pub struct PreviewDebuggerTargetId(1..=usize::MAX);
}

/// Opening the download staging folder registers the current native partition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageStagingFolderReadRequest {
    /// A fresh id for this launch's partition, stable across helper and service restarts.
    pub partition_id: ClientUuid,
}

/// Main reports the debug target behind one page's view, once the view exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageTargetReportRequest {
    /// The page.
    pub page_id: PreviewPageId,
    /// Its debug target.
    pub target_id: PreviewDebuggerTargetId,
    /// Present only on a visibility change for a target already registered on this connection.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewPageVisibility")]
    pub visibility: Option<PreviewPageVisibility>,
}

/// A change in whether the person can see the page, ordered even across a window move.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageVisibility {
    /// Increasing for the lifetime of the native view.
    pub revision: SafeInt<0>,
    /// A visible pane, a person marking its frozen page or a save still using its debugger.
    pub in_use: bool,
}

/// The exact hidden interval selected for idle or low-memory release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewHiddenView {
    /// The native debugger target.
    pub target_id: PreviewDebuggerTargetId,
    /// A page shown and then hidden again starts a new interval.
    pub revision: SafeInt<0>,
}

/// A native tab or a temporary sign-in view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewHostPage {
    /// Only a sign-in view belongs to no session.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionId")]
    pub session_id: Option<SessionId>,
    /// The exact view the service opened.
    pub page_id: PreviewPageId,
}

/// A tab close is unconditional. Resource release must still match the hidden view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageViewCloseRequest {
    /// The page to close.
    pub page: PreviewHostPage,
    /// A release carries the observation main must confirm just before disposing its view.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewHiddenView")]
    pub if_hidden: Option<PreviewHiddenView>,
}

/// Whether main disposed the view or kept it because the release was stale.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageViewCloseResponse {
    /// False keeps the live tab and its debugger.
    pub closed: bool,
}

/// One debugger message for one page, in either direction: the daemon sends a command to main, and
/// main returns the results and events to the daemon. The message is the debug protocol's own JSON
/// text, carried verbatim, so its keys keep their order and no member a page sends is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageDebuggerMessageRequest {
    /// The page.
    pub page_id: PreviewPageId,
    /// Only on an input command. Main returns this id with a download it starts.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewInputMessageId")]
    pub input_id: Option<PreviewInputMessageId>,
    /// The point already names a location in the fitted viewport. Never fit it a second time.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub viewport_input: Option<True>,
    /// The message's JSON text.
    pub message: String,
}

/// Main reports whether it holds an agent's size for a page, sent when it starts or stops holding
/// one (`Fill pane`, the session's end), so the relay refuses the scroll and pinch gestures only
/// while a size is held.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageSizeReportRequest {
    /// The page.
    pub page_id: PreviewPageId,
    /// Whether main holds a size for it.
    pub is_held: bool,
}

/// Main's orderly quit carried its site data to the background browser: the daemon has read main's
/// cookies and storage before answering, so a login made on the desktop survives its close.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageSiteDataCarryResponse {
    /// Always `true`.
    pub carried: True,
}

/// The daemon has main open the sign-in page, which belongs to no session, in a window of its own
/// showing the address line and nothing else; main reports its target as any page's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewSignInPageOpenRequest {
    /// The page the daemon minted for it.
    pub page_id: PreviewPageId,
    /// The site it opens on.
    pub origin: SiteOrigin,
    /// A linked viewer uses the partition's page without displaying a local window.
    pub streamed: bool,
}

/// When a press, a release or a key raises a page's menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PreviewMenuTriggerPhase {
    /// At the button's press or the key's down.
    Press,
    /// At the button's release or the key's up.
    Release,
}

/// The inputs that raise a page's menu on one operating system, as Chromium reads them there; main
/// marks each one it relays and the headless host numbers each one a device sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewMenuTriggerSet {
    /// When the right button raises it.
    pub right_button: PreviewMenuTriggerPhase,
    /// Whether a left press with Control raises it.
    pub has_control_left_press: bool,
    /// When the context-menu key alone raises it.
    pub context_menu_key: PreviewMenuTriggerPhase,
    /// Whether Shift+F10 at its press raises it.
    pub has_shift_f10_press: bool,
}

impl PreviewMenuTriggerSet {
    /// The set on `platform`: the right button at its press on macOS and Linux and its release on
    /// Windows, Control with the left press on macOS only, the context-menu key at its press on
    /// macOS and Linux and its release on Windows, and Shift+F10 at its press on Linux and Windows.
    pub const fn of(platform: Platform) -> Self {
        match platform {
            Platform::Darwin => Self {
                right_button: PreviewMenuTriggerPhase::Press,
                has_control_left_press: true,
                context_menu_key: PreviewMenuTriggerPhase::Press,
                has_shift_f10_press: false,
            },
            Platform::Linux => Self {
                right_button: PreviewMenuTriggerPhase::Press,
                has_control_left_press: false,
                context_menu_key: PreviewMenuTriggerPhase::Press,
                has_shift_f10_press: true,
            },
            Platform::Win32 => Self {
                right_button: PreviewMenuTriggerPhase::Release,
                has_control_left_press: false,
                context_menu_key: PreviewMenuTriggerPhase::Release,
                has_shift_f10_press: true,
            },
        }
    }
}

/// The receiving end took the report or the message.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewReceivedResponse {
    /// Always `true`.
    pub received: True,
}

/// Where a cookie is sent from another site's page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub enum PreviewCookieSameSite {
    /// Same-site requests only.
    Strict,
    /// Same-site requests and top-level navigations.
    Lax,
    /// Every request.
    None,
}

/// One cookie, in the record the daemon's browser library keeps. `expires` is in seconds since the
/// epoch, `-1` for a cookie that lasts the browsing session. Its value is a secret: it travels
/// only between the daemon and main, and its `Debug` form leaves it out.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreviewCookie {
    /// The cookie's name.
    pub name: String,
    /// The cookie's value.
    pub value: String,
    /// The domain it is sent to.
    pub domain: NonEmptyText,
    /// The path it is sent under.
    pub path: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// When it expires, in seconds since the epoch; `-1` for the browsing session.
    pub expires: Number,
    /// Whether scripts cannot read it.
    pub http_only: bool,
    /// Whether it is sent over `https:` only.
    pub secure: bool,
    /// Where it is sent from another site's page.
    pub same_site: PreviewCookieSameSite,
}

impl fmt::Debug for PreviewCookie {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreviewCookie")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("expires", &self.expires)
            .field("http_only", &self.http_only)
            .field("secure", &self.secure)
            .field("same_site", &self.same_site)
            .finish()
    }
}

/// A site's registrable domain, such as `example.com`, the unit site data is cleared by.
pub type PreviewSiteDomain = BoundedText<1, 253>;

/// Reads the Preview cookies of one registrable domain, or of every site where `domain` is absent,
/// as a host takes over from the other.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageCookieListRequest {
    /// The site.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewSiteDomain")]
    pub domain: Option<PreviewSiteDomain>,
}

/// Every cookie the read covers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageCookieListResponse {
    /// The cookies.
    pub cookies: Vec<PreviewCookie>,
}

/// Writes cookies into the Preview site data; a cookie with the same name, domain and path is
/// replaced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageCookieUpdateRequest {
    /// The cookies.
    pub cookies: Vec<PreviewCookie>,
}

/// How many of the cookies were written.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageCookieUpdateResponse {
    /// The count written.
    pub written: SafeInt<0>,
}

/// Clears one site's cookies across its registrable domain, parent-domain cookies included, and
/// nothing else: its storage, cache and service workers stay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageCookieClearRequest {
    /// The site.
    pub domain: PreviewSiteDomain,
}

/// Clears every kind of saved data for the named sites, or for every site where `origins` is
/// absent; a present list names at least one site.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageSiteDataClearRequest {
    /// The sites' origins.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedVec<PreviewAddress, 1, { usize::MAX }>")]
    pub origins: Option<BoundedVec<PreviewAddress, 1, { usize::MAX }>>,
}

/// The clear finished.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewClearedResponse {
    /// Always `true`.
    pub cleared: True,
}

/// The right-click menu a press main relayed raised, for which main pops no menu, as the view's
/// `context-menu` event reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire carries each switch as its own boolean member"
)]
pub struct PreviewPageMenu {
    /// Where it opened, in view points.
    pub point: PreviewPoint,
    /// The address of the frame it opened in.
    pub frame_address: PreviewAddress,
    /// The link under the press.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PreviewAddress")]
    pub link_url: Option<PreviewAddress>,
    /// Whether the press landed in a field that takes text.
    pub is_editable: bool,
    /// Whether the page allows a cut there.
    pub can_cut: bool,
    /// Whether the page allows a copy there.
    pub can_copy: bool,
    /// Whether the page allows select all there.
    pub can_select_all: bool,
    /// The selected text; absent where the page allows no copy, as in a password field.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub selection_text: Option<String>,
}

/// Main reports the menu a relayed press raised, named by that press's message id; it sends none
/// where another press at that moment could have raised the same menu. The daemon hands it to the
/// device whose press it was and drops it for an agent's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageMenuReportRequest {
    /// The page.
    pub page_id: PreviewPageId,
    /// The relayed press.
    pub message_id: PreviewInputMessageId,
    /// The menu.
    pub menu: PreviewPageMenu,
}

/// Main reports that a press or key at the machine reached a page, once after each relayed input
/// to it, so the page's next download or picker call is the person's at the machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageLocalInputReportRequest {
    /// The page.
    pub page_id: PreviewPageId,
}

/// A device's act from a menu main reported, naming the menu by its press's message id. Main
/// applies it in the frame holding focus while that menu is still the page's current one, and
/// otherwise refuses it with `preview.editRefused`, changing nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct PreviewPageEditRequest {
    /// The page.
    pub page_id: PreviewPageId,
    /// The menu's press.
    pub message_id: PreviewInputMessageId,
    /// The act.
    pub edit: PreviewMenuEdit,
}

methods! {
    /// The `preview.*` link methods the daemon answers; main is their only caller.
    pub const PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS = [
        /// Main reports a page's debug target; its first report makes the connection the page
        /// host.
        PreviewPageTargetReport = mutation "preview.page.target.report" {
            mutating: false,
            takes_call_slot: false,
            params: PreviewPageTargetReportRequest,
            result: PreviewReceivedResponse,
            refusals: [PreviewPageHostAlreadyHeld, AuthCallerRefused],
        },
        /// Main returns a page's debugger results and events.
        PreviewPageDebuggerReport = mutation "preview.page.debugger.report" {
            mutating: false,
            takes_call_slot: false,
            params: PreviewPageDebuggerMessageRequest,
            result: PreviewReceivedResponse,
            refusals: [],
        },
        /// Main reports the menu a relayed press raised.
        PreviewPageMenuReport = mutation "preview.page.menu.report" {
            mutating: false,
            takes_call_slot: false,
            params: PreviewPageMenuReportRequest,
            result: PreviewReceivedResponse,
            refusals: [],
        },
        /// Main reads the folder it writes a relayed download into, once per connection; the read
        /// makes the connection the page host.
        PreviewPageStagingFolderRead = query "preview.page.stagingFolder.read" {
            mutating: false,
            params: PreviewPageStagingFolderReadRequest,
            result: PreviewPageStagingFolderReadResponse,
            refusals: [PreviewPageHostAlreadyHeld, AuthCallerRefused],
        },
        /// Main reports that input at the machine reached a page.
        PreviewPageLocalInputReport = mutation "preview.page.localInput.report" {
            mutating: false,
            takes_call_slot: false,
            params: PreviewPageLocalInputReportRequest,
            result: PreviewReceivedResponse,
            refusals: [],
        },
        /// Main reports that it started or stopped holding an agent's size for a page.
        PreviewPageSizeReport = mutation "preview.page.size.report" {
            mutating: false,
            takes_call_slot: false,
            params: PreviewPageSizeReportRequest,
            result: PreviewReceivedResponse,
            refusals: [],
        },
        /// Main's orderly quit has the daemon read main's cookies and storage before main's
        /// connection closes; main waits on the answer for a bounded time.
        PreviewPageSiteDataCarry = mutation "preview.page.siteData.carry" {
            mutating: true,
            params: EmptyPayload,
            result: PreviewPageSiteDataCarryResponse,
            refusals: [],
        },
        /// Main reports a relayed download at its start and in its end state.
        PreviewPageDownloadReport = mutation "preview.page.download.report" {
            mutating: true,
            params: PreviewPageDownloadReportRequest,
            result: PreviewPageDownloadReportResponse,
            refusals: [PreviewFilePathRefused],
        },
        /// Main, in a desktop app reaching another machine, reads one part of a save its own
        /// daemon kept for it.
        PreviewSaveRead = query "preview.save.read" {
            mutating: false,
            params: PreviewSaveReadRequest,
            result: PreviewSaveReadResponse,
            refusals: [],
        },
    ];
}

methods! {
    /// The `preview.*` methods main's page host answers. The daemon is their only caller, over the
    /// connection the app dials, so they never join the daemon's own method map.
    pub const PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS = [
        /// Reads the desktop's embedded Chromium version even when no view is attached.
        PreviewPageChromiumRead = query "preview.page.chromium.read" {
            mutating: false,
            params: EmptyPayload,
            result: InstalledChromiumReading,
            refusals: [],
        },
        /// Creates the session's isolated native view at a blank page and returns its target.
        PreviewPageViewOpen = mutation "preview.page.view.open" {
            mutating: true,
            params: PreviewPageRequest,
            result: PreviewPageTargetReportRequest,
            refusals: [],
        },
        /// Disposes the page's native view and debugger.
        PreviewPageViewClose = mutation "preview.page.view.close" {
            mutating: true,
            params: PreviewPageViewCloseRequest,
            result: PreviewPageViewCloseResponse,
            refusals: [],
        },
        /// Sends a debugger command to a page.
        PreviewPageDebuggerSend = mutation "preview.page.debugger.send" {
            mutating: true,
            params: PreviewPageDebuggerMessageRequest,
            result: PreviewReceivedResponse,
            refusals: [],
        },
        /// Applies a device's menu act to a page.
        PreviewPageEdit = mutation "preview.page.edit" {
            mutating: true,
            params: PreviewPageEditRequest,
            result: PreviewMenuEditResponse,
            refusals: [PreviewEditRefused],
        },
        /// Reads cookies.
        PreviewPageCookieList = query "preview.page.cookie.list" {
            mutating: false,
            params: PreviewPageCookieListRequest,
            result: PreviewPageCookieListResponse,
            refusals: [],
        },
        /// Writes cookies.
        PreviewPageCookieUpdate = mutation "preview.page.cookie.update" {
            mutating: true,
            params: PreviewPageCookieUpdateRequest,
            result: PreviewPageCookieUpdateResponse,
            refusals: [],
        },
        /// Clears one site's cookies.
        PreviewPageCookieClear = mutation "preview.page.cookie.clear" {
            mutating: true,
            params: PreviewPageCookieClearRequest,
            result: PreviewClearedResponse,
            refusals: [],
        },
        /// Clears site data.
        PreviewPageSiteDataClear = mutation "preview.page.siteData.clear" {
            mutating: true,
            params: PreviewPageSiteDataClearRequest,
            result: PreviewClearedResponse,
            refusals: [],
        },
        /// Opens the sign-in page in a window of main's.
        PreviewSignInPageOpen = mutation "preview.signInPage.open" {
            mutating: true,
            params: PreviewSignInPageOpenRequest,
            result: PreviewReceivedResponse,
            refusals: [],
        },
    ];
}

ts_constants! {
    /// The longest staged-file id main or the daemon mints.
    PREVIEW_STAGED_FILE_ID_MAX_LEN = PREVIEW_STAGED_FILE_ID_MAX_LEN;
    /// The free space, in bytes, a download leaves on the staging folder's volume; main cancels
    /// one that would leave less and reports it `lowDiskSpace`.
    PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES = PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES;
    /// The inputs that raise a page's menu, keyed by operating system.
    PREVIEW_MENU_TRIGGER_SETS = Platform::VARIANTS
        .iter()
        .map(|platform| (*platform, PreviewMenuTriggerSet::of(*platform)))
        .collect::<std::collections::BTreeMap<_, _>>();
    /// A second connection asked to be the page host while another holds the role.
    PREVIEW_PAGE_HOST_ALREADY_HELD_CODE = RefusalCode::PreviewPageHostAlreadyHeld;
}

/// The TypeScript module of the page host's link.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "preview/page-host",
    doc: "The Preview page host's link between the daemon and the desktop's main process: debug \
          targets, debugger traffic, held sizes, menus and what raises them, input at the \
          machine, downloads, staged files, menu acts, cookies, site data and its carry at quit, \
          and the sign-in page.",
    definitions: &[
        Definition::read::<PreviewDebuggerTargetId>(),
        Definition::read::<PreviewPageVisibility>(),
        Definition::read::<PreviewPageTargetReportRequest>(),
        Definition::read::<PreviewHiddenView>(),
        Definition::read::<PreviewHostPage>(),
        Definition::read::<PreviewPageViewCloseRequest>(),
        Definition::read::<PreviewPageViewCloseResponse>(),
        Definition::read::<PreviewPageDebuggerMessageRequest>(),
        Definition::read::<PreviewReceivedResponse>(),
        Definition::read::<PreviewPageSizeReportRequest>(),
        Definition::read::<PreviewPageSiteDataCarryResponse>(),
        Definition::read::<PreviewSignInPageOpenRequest>(),
        Definition::read::<PreviewMenuTriggerPhase>(),
        Definition::read::<PreviewMenuTriggerSet>(),
        Definition::read::<PreviewPageMenu>(),
        Definition::read::<PreviewPageMenuReportRequest>(),
        Definition::read::<PreviewPageStagingFolderReadRequest>(),
        Definition::read::<PreviewPageStagingFolderReadResponse>(),
        Definition::read::<PreviewPageLocalInputReportRequest>(),
        Definition::read::<PreviewStagedFileId>(),
        Definition::read::<PreviewDownloadState>(),
        Definition::read::<PreviewPageDownloadReportRequest>(),
        Definition::read::<PreviewDownloadVerdict>(),
        Definition::read::<PreviewPageDownloadReportResponse>(),
        Definition::read::<PreviewSaveReadRequest>(),
        Definition::read::<PreviewSaveReadResponse>(),
        Definition::read::<PreviewPageEditRequest>(),
        Definition::read::<PreviewCookieSameSite>(),
        Definition::read::<PreviewCookie>(),
        Definition::read::<PreviewPageCookieListRequest>(),
        Definition::read::<PreviewPageCookieListResponse>(),
        Definition::read::<PreviewPageCookieUpdateRequest>(),
        Definition::read::<PreviewPageCookieUpdateResponse>(),
        Definition::read::<PreviewPageCookieClearRequest>(),
        Definition::read::<PreviewPageSiteDataClearRequest>(),
        Definition::read::<PreviewClearedResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[
        &PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS,
        &PREVIEW_PAGE_HOST_METHOD_DESCRIPTORS,
    ],
};

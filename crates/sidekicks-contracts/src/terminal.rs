//! A session's shells as a client addresses them: the live list, opening, closing and ordering,
//! one shell's output stream, writing and resizing, the appearance a program's questions about its
//! terminal are answered from, and (in [`control`]) flow control and the per-shell control lease.
//!
//! Every request names the session and the terminal, and a take or a write names the pane's output
//! subscription it comes through. A request naming a shell its session does not have is refused
//! `terminal.notFound`, so a terminal id alone never reaches another session's shell. The
//! flow-control signal is the one exception: naming such a shell changes nothing, since it may race
//! a closing shell. A take or write whose subscription is not the calling connection's open
//! subscription to that shell is refused `terminal.output.subscriptionNotFound`, so a hold is never
//! bound to another connection's pane.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::color::HexColor;
use crate::command::ExitCode;
use crate::event::registry::SessionEventType;
use crate::jsonrpc::framing::MAX_ONE_ATTACHMENT_BYTES;
use crate::jsonrpc::refusal::RefusalCode;
use crate::jsonrpc::streaming::{
    STREAM_FRAME_MAX_CHANGES, SubscribeAcknowledgmentResponse, SubscriptionId,
};
use crate::method::KeyedRequest;
use crate::method::methods;
use crate::method_descriptor::NullPayload;
use crate::provider::driver::runtime_binding::RuntimeBindingId;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::attachment::Bytes;
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::{BoundedInt, SafeInt};
use crate::wire::list::{BoundedVec, ListKey, UniqueList};
use crate::wire::text::{BoundedText, NonEmptyText, branded_text};
use crate::wire::{NullableSchema, True, nullable};
use control::{
    LeaseVersion, TERMINAL_CONTROL_METHOD_DESCRIPTORS, TerminalControlChangedPayload,
    TerminalControlChangedReason, TerminalControlHeldByOtherDetails, TerminalControlHolder,
    TerminalControlTakeRequest, TerminalControlTakeResponse, TerminalFlowControlUpdateRequest,
    TerminalFlowControlUpdateResponse,
};

pub mod control;

ts_constants! {
    /// How many colors a terminal's ANSI palette holds: eight and their eight bright forms.
    pub const TERMINAL_PALETTE_LENGTH: usize = 16;
    /// The longest terminal id the daemon accepts.
    pub const TERMINAL_ID_MAX_LEN: usize = 256;
    /// The longest title a shell carries on the wire, in code points; the daemon cuts a longer
    /// title the shell sets to whole graphemes within it, and within it to whole code points only
    /// when one grapheme alone is longer.
    pub const SHELL_TITLE_MAX_LEN: usize = 256;
    /// The most UTF-8 bytes one `terminal.write`'s `data` holds, counted on its text before JSON
    /// escapes it, so a client splits a paste by the text's own bytes.
    pub const TERMINAL_WRITE_MAX_BYTES: usize = 65_536;
    /// How many writes to one shell a client keeps waiting for an answer before it joins its next
    /// typed keys into later writes, sent in order as answers return.
    pub const TERMINAL_WRITES_WAITING_PER_SHELL: usize = 8;
    /// How many of one connection's writes to one shell may wait for an answer; a write that finds
    /// this many waiting is refused `terminal.write.limitReached`. Twice the client's own figure,
    /// so an interrupt, quit or suspend key sent at once with the keys before it still fits.
    pub const TERMINAL_WRITES_WAITING_LIMIT: usize = 2 * TERMINAL_WRITES_WAITING_PER_SHELL;
    /// Interrupt, quit and suspend. Only the terminal decides if one is a signal.
    pub const TERMINAL_SIGNAL_KEYS: [char; 3] = ['\u{3}', '\u{1c}', '\u{1a}'];
    /// The subscription ended before the shell could receive the write.
    TERMINAL_OUTPUT_SUBSCRIPTION_NOT_FOUND_CODE = RefusalCode::TerminalOutputSubscriptionNotFound;
    /// The paste already ended. Discard its unsent tail.
    TERMINAL_PASTE_ENDED_CODE = RefusalCode::TerminalPasteEnded;
    /// The paste was interrupted. Discard its unsent tail.
    TERMINAL_PASTE_INTERRUPTED_CODE = RefusalCode::TerminalPasteInterrupted;
    /// The event every change of one shell's holder is broadcast on.
    pub const TERMINAL_CONTROL_CHANGED_EVENT: &str =
        SessionEventType::TerminalControlChanged.as_str();
    /// Every reason a shell's holder can change.
    TERMINAL_CONTROL_CHANGED_REASONS = TerminalControlChangedReason::VARIANTS;
}

branded_text! {
    /// The daemon-minted id of one shell in a session, opaque to every client.
    pub struct TerminalId(1..=TERMINAL_ID_MAX_LEN);
}

/// How many bytes of a shell's output, its marks taken out, came before a point in its stream.
pub type OutputOffset = SafeInt<0>;

/// `terminal.subscribe`: the session whose shells the subscription follows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
}

/// Why a terminal could not start. Only a missing program carries its path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum TerminalStartFailure {
    /// The system cannot allocate another terminal or process.
    SystemLimitReached {},
    /// The session's working folder is missing or no longer a directory.
    WorkingFolderGone {},
    /// The background service is draining its terminals.
    ServiceStopping {},
    /// The file system or its quota has no room for the shell's startup files.
    DiskFull {},
    /// The system refused access to the working folder.
    WorkingFolderAccessDenied {},
    /// The requested terminal program was not found.
    ProgramNotFound {
        /// The name or path the shell would have started with.
        program: NonEmptyText,
    },
    /// The background service logged a different failure.
    Other {},
}

/// A shell that exits or cannot start keeps its entry until the tab is closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TerminalShellStatus {
    /// Running.
    Running {},
    /// Its program ended.
    Exited {
        /// The program's exit code.
        exit_code: ExitCode,
    },
    /// It could not start.
    DidNotStart {
        /// What prevented the shell from starting.
        cause: TerminalStartFailure,
    },
}

/// The end of the last command a shell ran, as its own command-end mark reported it, so a screen
/// can tell one end from the next and mark a tab whose command ended while it was not on screen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalCommandEnd {
    /// The exit code the shell reported for the command.
    pub exit_code: ExitCode,
    /// When the daemon read the mark.
    #[garde(dive)]
    pub ended_at: WireInstant,
}

/// The latest marked command and the last byte that could be shared when
/// the person selected it. The id is unrelated to the shell's private marks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalOutputSelection {
    /// An opaque id scoped to this shell.
    pub id: ClientUuid,
    /// The first retained byte within the command.
    pub from: OutputOffset,
    /// Bytes after this cursor were never part of the selection.
    pub through: OutputOffset,
}

/// Which single action the person can direct an agent to perform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum TerminalAction {
    /// Share the selected terminal's details.
    List,
    /// Share one excerpt of the selected command's rendered output.
    Read,
    /// Type the command on the card into one existing terminal.
    Run,
    /// Create a visible terminal and type the command on the card.
    OpenAndRun,
}

/// A one-time request and its answer. A request can leave target selection
/// to the person. Only a read answer carries an output selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalDirection {
    /// The operation shown on the card.
    pub action: TerminalAction,
    /// The chosen existing terminal.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TerminalId")]
    pub terminal_id: Option<TerminalId>,
    /// The approved command output, never the entire terminal.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TerminalOutputSelection")]
    pub output: Option<TerminalOutputSelection>,
}

impl TerminalDirection {
    /// An existing shell must be chosen once. A new tab can never stand in
    /// for it, and only an output read may name a range.
    pub fn accepts(&self, choice: &Self) -> bool {
        self.action == choice.action
            && self
                .terminal_id
                .as_ref()
                .is_none_or(|id| Some(id) == choice.terminal_id.as_ref())
            && choice.terminal_id.is_some() == (self.action != TerminalAction::OpenAndRun)
            && match &choice.output {
                Some(output) => self.action == TerminalAction::Read && output.from < output.through,
                None => self.action != TerminalAction::Read,
            }
    }
}

/// One shell as the tab strip draws it. `title` is the title the shell set for itself, or its
/// program's base name until it sets one. `holder` is `null` while nobody holds the shell, and
/// `leaseVersion` is the lease version that holder was read at. `lastCommandEnd` is `null` until a
/// command run in the shell, by the person or an agent, ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalListEntry {
    /// A provider conversation is for the person alone. It is never a command tool target.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub is_conversation: Option<True>,
    /// The shell.
    pub terminal_id: TerminalId,
    /// The original tab across deliberate restarts. Only `terminal_id` addresses a process.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TerminalId")]
    pub restored_tab_id: Option<TerminalId>,
    /// Its title.
    pub title: BoundedText<1, SHELL_TITLE_MAX_LEN>,
    /// Where its process stands.
    pub status: TerminalShellStatus,
    /// Who holds it, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<TerminalControlHolder>")]
    #[garde(dive)]
    pub holder: Option<TerminalControlHolder>,
    /// The lease version the holder was read at.
    pub lease_version: LeaseVersion,
    /// Its last command's end, or `null`.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<TerminalCommandEnd>")]
    #[garde(dive)]
    pub last_command_end: Option<TerminalCommandEnd>,
    /// Selectable output of the latest marked command, if any.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TerminalOutputSelection")]
    pub recent_output: Option<TerminalOutputSelection>,
}

/// The session's whole set of shells, sent on every change, in tab order. The order is the
/// daemon's, so every device draws the same strip. A shell gone before the list was first read is
/// not in it, and a shell appears at most once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalListUpdate {
    /// The session.
    #[garde(skip)]
    pub session_id: SessionId,
    /// Its shells, in tab order.
    #[garde(dive)]
    pub terminals: UniqueList<TerminalListEntry, 0, { usize::MAX }>,
}

/// `terminal.open`: a login shell or an explicit transfer of the session's current conversation.
/// The request carries no program, arguments or folder. The caller mints the key, and a
/// retry with the same key never opens a second shell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalOpenRequest {
    /// The session.
    pub session_id: SessionId,
    /// The caller's key for this open.
    pub client_idempotency_key: ClientUuid,
    /// Present for an automatic first tab, even when empty. The pane's first listing
    /// already showed these tabs ended. New arrivals, including failed starts, are shared.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UniqueList<TerminalId, 0, { usize::MAX }>")]
    #[garde(dive)]
    pub ended_on_arrival: Option<UniqueList<TerminalId, 0, { usize::MAX }>>,
    /// Present only for a handoff requested by the desktop on the host device.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RuntimeBindingId")]
    pub resume_binding_id: Option<RuntimeBindingId>,
}

impl KeyedRequest for TerminalOpenRequest {}

/// The selected shell's id. A shell that fails to start still has one. Its tab stays and its
/// list entry reads `didNotStart` with the cause.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalOpenResponse {
    /// The shell.
    pub terminal_id: TerminalId,
}

/// `terminal.close`: closes one shell and ends its process; closing several sends this once per
/// shell. The daemon refuses it while a run holds the shell, and while another device holds it
/// unless `force` is true, which the screen sends only after the person confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalCloseRequest {
    /// The session.
    pub session_id: SessionId,
    /// The shell.
    pub terminal_id: TerminalId,
    /// Whether to close it off another device.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub force: Option<bool>,
}

/// `terminal.reorder`: the session's shells in their new tab order, each named at most once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalReorderRequest {
    /// The session.
    #[garde(skip)]
    pub session_id: SessionId,
    /// The shells, in their new order.
    #[garde(dive)]
    pub terminal_ids: UniqueList<TerminalId, 1, { usize::MAX }>,
}

/// `terminal.output.subscribe`: the shell whose output the subscription streams. `afterOffset` is
/// where a watcher that reconnects got to: while that offset is still inside the scrollback window
/// it gets only the bytes after it, and a fresh `scrollback` otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalOutputSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
    /// The shell.
    pub terminal_id: TerminalId,
    /// The output offset the watcher already has.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OutputOffset")]
    pub after_offset: Option<OutputOffset>,
    /// Opens only the input binding while pending writes finish without a pane. No output or
    /// scrollback is sent and the stream ends with the shell.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub send_only: Option<bool>,
}

/// One change on a shell's output stream; `cursor` is the shell's output offset once the change is
/// applied, in bytes since the shell started. `scrollback` opens the scrollback window, starting at
/// its first whole line, with the columns and rows it was last drawn at (so a running program's
/// boxes come back unwrapped) and who holds it at which lease version; a window too large for one
/// message goes on in `scrollbackContinuation` changes, each in a frame of its own, before any
/// output. `output` is what the shell wrote next, in order; `exited` is its program's end. Output
/// and scrollback travel as raw bytes, an attachment each, with no character held back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum TerminalOutputChange {
    /// The scrollback window opens.
    Scrollback {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The window's bytes.
        data: Bytes<0, MAX_ONE_ATTACHMENT_BYTES>,
        /// The columns it was last drawn at.
        columns: SafeInt<1>,
        /// The rows it was last drawn at.
        rows: SafeInt<1>,
        /// Who holds the shell, or `null`.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<TerminalControlHolder>")]
        #[garde(dive)]
        holder: Option<TerminalControlHolder>,
        /// The lease version the holder was read at.
        lease_version: LeaseVersion,
        /// The output offset after the change.
        cursor: OutputOffset,
    },
    /// The scrollback window goes on.
    ScrollbackContinuation {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The window's next bytes.
        data: Bytes<1, MAX_ONE_ATTACHMENT_BYTES>,
        /// The output offset after the change.
        cursor: OutputOffset,
    },
    /// What the shell wrote next.
    Output {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The bytes.
        data: Bytes<1, MAX_ONE_ATTACHMENT_BYTES>,
        /// The output offset after the change.
        cursor: OutputOffset,
    },
    /// The shell's program ended.
    Exited {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The program's exit code.
        exit_code: ExitCode,
        /// The output offset after the change.
        cursor: OutputOffset,
    },
}

/// One notify of a shell's output stream. The first frame opens with the `scrollback` change, and
/// the frames that continue the window follow it. A watcher that fell behind stops receiving
/// output, and once it has caught up its next frame carries the drop mark and a fresh `scrollback`
/// change, so it redraws from the scrollback window and no byte reaches it twice; one still behind
/// when the shell exits gets the drop mark, a fresh `scrollback` change and the `exited` change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalOutputFrame {
    /// The changes, oldest first.
    #[garde(dive)]
    pub changes: BoundedVec<TerminalOutputChange, 1, STREAM_FRAME_MAX_CHANGES>,
    /// Present on the frame after a drop.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    #[garde(skip)]
    pub dropped: Option<True>,
}

/// `terminal.write`: input for one shell, written as it arrives; the writer's connection must hold
/// the shell. The write is bound to `outputSubscriptionId`, the writing pane's own
/// output feed (`terminal.output.subscribe`) of that shell: a first write to a shell nobody holds
/// takes it through that subscription, and a holding connection's write binds it to the hold.
/// `keys` is typed text. A `paste` is pasted text sent in one or more parts, each under the wire's
/// message cap. Each names its `pasteId` and zero-based `partIndex`. Only the next part on the
/// same connection continues a paste. The last part sets `isLastPart`. When the
/// program in the shell asked for pasted text to be marked as pasted, the daemon marks the whole
/// paste once around all its parts. Other writes wait for that paste to finish. An interrupt
/// can pass queued paste text only if the terminal turns it into a signal. Each write's `data`
/// is at most
/// `TERMINAL_WRITE_MAX_BYTES` of UTF-8. The daemon answers a write once the shell's write queue
/// takes it, which it does while the queue holds less than 64 KiB, so typing into a program that
/// is not reading holds no call open and a paste past the queue's bound is paced by the shell. A
/// write takes no slot of the connection's call cap: a client keeps at most
/// `TERMINAL_WRITES_WAITING_PER_SHELL` writes per shell waiting for an answer, and the daemon
/// refuses one that finds `TERMINAL_WRITES_WAITING_LIMIT` of its connection's writes to that shell
/// waiting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum TerminalWriteRequest {
    /// Typed text.
    Keys {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The writing pane's output subscription.
        output_subscription_id: SubscriptionId,
        /// The text, at most [`TERMINAL_WRITE_MAX_BYTES`] of UTF-8.
        #[garde(length(bytes, max = TERMINAL_WRITE_MAX_BYTES))]
        #[schemars(extend("maxUtf8Bytes" = TERMINAL_WRITE_MAX_BYTES))]
        data: String,
    },
    /// A key sent ahead of queued paste text. Deliver it only if it is a signal key.
    Interrupt {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The writing pane's output subscription.
        output_subscription_id: SubscriptionId,
        /// The key's ASCII byte.
        key: BoundedInt<0, 127>,
    },
    /// One part of a paste.
    Paste {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The writing pane's output subscription.
        output_subscription_id: SubscriptionId,
        /// The part's text, at most [`TERMINAL_WRITE_MAX_BYTES`] of UTF-8.
        #[garde(length(bytes, max = TERMINAL_WRITE_MAX_BYTES))]
        #[schemars(extend("maxUtf8Bytes" = TERMINAL_WRITE_MAX_BYTES))]
        data: String,
        /// The paste, minted by the client.
        paste_id: ClientUuid,
        /// Zero opens the paste. Each later part advances by one, even over a pane rebind.
        part_index: SafeInt<0>,
        /// Whether this is the paste's last part.
        is_last_part: bool,
    },
}

/// Whether the terminal took the write or needs a plain key in its original place.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase")]
#[garde(allow_unvalidated)]
pub enum TerminalWriteResponse {
    /// The terminal took the write, cutting earlier pastes for an interrupt.
    Accepted,
    /// The attempted interrupt was a plain key. Send it in order with ordinary keys.
    InOrder,
}

/// `terminal.resize`: a shell's new size in character cells. Only a connection holding it sets it;
/// watchers follow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct TerminalResizeRequest {
    /// The session.
    pub session_id: SessionId,
    /// The shell.
    pub terminal_id: TerminalId,
    /// Columns.
    pub columns: SafeInt<1>,
    /// Rows.
    pub rows: SafeInt<1>,
}

/// The colors a terminal draws with, which a program asking its terminal for them is answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalColors {
    /// The text color.
    pub foreground: HexColor,
    /// The background.
    pub background: HexColor,
    /// The cursor.
    pub cursor: HexColor,
    /// The sixteen ANSI colors in their numbered order, black first and bright white last.
    pub palette: BoundedVec<HexColor, TERMINAL_PALETTE_LENGTH, TERMINAL_PALETTE_LENGTH>,
}

/// One character cell of a pane's grid, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalCellSize {
    /// Width.
    pub width: SafeInt<1>,
    /// Height.
    pub height: SafeInt<1>,
}

/// `terminal.appearance.report`: the appearance the daemon answers a program's questions about
/// its terminal from, as no screen answers them. `consoleTheme` is the console theme's terminal
/// colors, which the desktop reports on connecting and at every change of appearance; it serves
/// every shell whose holder reported none. `holdingPane` is the colors and cell size of the pane
/// holding the shell, which only a connection the shell's hold is bound to may report, refused as a
/// resize from another is; it outranks the console theme until the shell changes holder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "source",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum TerminalAppearanceReportRequest {
    /// The person cleared one pane locally. Invalidate its shareable excerpt
    /// without changing the terminal, its scrollback or its input.
    ClearedPane {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
    },
    /// The console theme's colors.
    ConsoleTheme {
        /// The colors.
        colors: TerminalColors,
    },
    /// The holding pane's colors and cell size.
    HoldingPane {
        /// The session.
        session_id: SessionId,
        /// The shell.
        terminal_id: TerminalId,
        /// The colors.
        colors: TerminalColors,
        /// The cell size.
        cell_size: TerminalCellSize,
    },
}

methods! {
    /// Every `terminal.*` method.
    pub const TERMINAL_METHOD_DESCRIPTORS = [
        /// Follows the session's shells.
        TerminalSubscribe = subscription "terminal.subscribe" {
            mutating: false,
            params: TerminalSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: TerminalListUpdate,
            refusals: [SessionNotFound],
        },
        /// Opens another shell.
        TerminalOpen = mutation "terminal.open" {
            mutating: true,
            params: TerminalOpenRequest,
            result: TerminalOpenResponse,
            refusals: [SessionNotFound, TerminalChatUnsupported, SessionChangeRefused],
        },
        /// Closes one shell.
        TerminalClose = mutation "terminal.close" {
            mutating: true,
            params: TerminalCloseRequest,
            result: NullPayload,
            refusals: [SessionNotFound, TerminalNotFound, TerminalControlHeldByOther],
        },
        /// Reorders the session's shells.
        TerminalReorder = mutation "terminal.reorder" {
            mutating: true,
            params: TerminalReorderRequest,
            result: NullPayload,
            refusals: [SessionNotFound, TerminalNotFound],
        },
        /// Streams one shell's output.
        TerminalOutputSubscribe = subscription "terminal.output.subscribe" {
            mutating: false,
            params: TerminalOutputSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: TerminalOutputFrame,
            refusals: [SessionNotFound, TerminalNotFound],
        },
        /// Writes input to one shell.
        TerminalWrite = mutation "terminal.write" {
            mutating: true,
            takes_call_slot: false,
            params: TerminalWriteRequest,
            result: TerminalWriteResponse,
            refusals: [
                SessionNotFound,
                TerminalNotFound,
                TerminalControlNotHeld,
                TerminalOutputSubscriptionNotFound,
                TerminalPasteEnded,
                TerminalPasteInterrupted,
                TerminalWriteLimitReached,
            ],
        },
        /// Resizes one shell.
        TerminalResize = mutation "terminal.resize" {
            mutating: true,
            params: TerminalResizeRequest,
            result: NullPayload,
            refusals: [
                SessionNotFound,
                TerminalNotFound,
                TerminalControlHeldByOther,
                TerminalControlNotHeld,
            ],
        },
        /// Reports a visual clear, terminal colors or grid cell size.
        TerminalAppearanceReport = mutation "terminal.appearance.report" {
            mutating: true,
            params: TerminalAppearanceReportRequest,
            result: NullPayload,
            refusals: [
                SessionNotFound,
                TerminalNotFound,
                TerminalControlHeldByOther,
                TerminalControlNotHeld,
            ],
        },
    ];
}

/// The TypeScript module of a session's shells.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "terminal",
    doc: "A session's shells as a client addresses them: the live list, opening, closing and \
          ordering, one shell's output stream, writing and resizing, terminal appearance, flow \
          control, and the per-shell control lease.",
    definitions: &[
        Definition::read::<TerminalId>(),
        Definition::read::<TerminalControlHolder>(),
        Definition::read::<TerminalSubscribeRequest>(),
        Definition::read::<TerminalStartFailure>(),
        Definition::read::<TerminalShellStatus>(),
        Definition::read::<TerminalCommandEnd>(),
        Definition::read::<TerminalAction>(),
        Definition::read::<TerminalDirection>(),
        Definition::read::<TerminalOutputSelection>(),
        Definition::read::<TerminalListEntry>(),
        Definition::read::<TerminalListUpdate>().checked(),
        Definition::read::<TerminalOpenRequest>(),
        Definition::read::<TerminalOpenResponse>(),
        Definition::read::<TerminalCloseRequest>(),
        Definition::read::<TerminalReorderRequest>(),
        Definition::read::<TerminalOutputSubscribeRequest>(),
        Definition::read::<TerminalOutputChange>(),
        Definition::read::<TerminalOutputFrame>().checked(),
        Definition::read::<TerminalWriteRequest>(),
        Definition::read::<TerminalWriteResponse>(),
        Definition::read::<TerminalResizeRequest>(),
        Definition::read::<TerminalColors>(),
        Definition::read::<TerminalCellSize>(),
        Definition::read::<TerminalAppearanceReportRequest>().checked(),
        Definition::read::<TerminalFlowControlUpdateRequest>(),
        Definition::read::<TerminalFlowControlUpdateResponse>(),
        Definition::read::<TerminalControlTakeRequest>(),
        Definition::read::<TerminalControlTakeResponse>(),
        Definition::read::<TerminalControlChangedReason>(),
        Definition::read::<TerminalControlChangedPayload>().checked(),
        Definition::read::<TerminalControlHeldByOtherDetails>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[
        &TERMINAL_METHOD_DESCRIPTORS,
        &TERMINAL_CONTROL_METHOD_DESCRIPTORS,
    ],
};

impl ListKey for TerminalListEntry {
    type Key = TerminalId;
    const KEY_MEMBER: Option<&'static str> = Some("terminalId");

    fn list_key(&self) -> TerminalId {
        self.terminal_id.clone()
    }

    fn validate_item(&self, parent: &mut dyn FnMut() -> garde::Path, report: &mut garde::Report) {
        garde::Validate::validate_into(self, &(), parent, report);
    }
}

impl ListKey for TerminalId {
    type Key = Self;

    fn list_key(&self) -> Self {
        self.clone()
    }

    // An id carries no rule its read does not hold.
    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

#[cfg(test)]
mod tests {
    use garde::Validate;
    use serde_json::json;

    use super::{TERMINAL_WRITE_MAX_BYTES, TerminalWriteRequest};

    #[test]
    fn a_write_s_data_fits_its_byte_cap_in_utf8_on_both_arms() {
        let write = |kind: &str, data: String| -> TerminalWriteRequest {
            let mut request = json!({
                "kind": kind,
                "sessionId": "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e",
                "terminalId": "terminal-1",
                "outputSubscriptionId": "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0001",
                "data": data,
            });
            if kind == "paste" {
                request["pasteId"] = json!("0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0002");
                request["partIndex"] = json!(0);
                request["isLastPart"] = json!(true);
            }
            serde_json::from_value(request).expect("a well-formed write")
        };
        // Newlines and quotes at the cap fit, though their JSON escapes double them; text one
        // byte past it does not, though it holds about half as many characters.
        let fitting = "\n\"".repeat(TERMINAL_WRITE_MAX_BYTES / 2);
        let over = "é".repeat(TERMINAL_WRITE_MAX_BYTES / 2) + "a";
        for kind in ["keys", "paste"] {
            assert!(write(kind, fitting.clone()).validate().is_ok(), "{kind}");
            assert!(write(kind, over.clone()).validate().is_err(), "{kind}");
        }
    }
}

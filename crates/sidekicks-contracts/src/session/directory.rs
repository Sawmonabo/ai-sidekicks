//! The session directory as a client reads and moves it: the live sessions list and its entries,
//! creating a session (where it works and who leads it), converting a chat to a project, forking a
//! session, moving its working folder and the details of the refusals a lost one raises, the
//! terminal pane's overview, and the method table for these verbs and for
//! `session.event.subscribe`, whose frames carry each event as its envelope, so a type the wire has
//! no payload variant for still parses.

use crate::workflow::definition::document::WorkflowDefinitionId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::IntoStaticStr;

use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use crate::git::shared::GitRefName;
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::place::Place;
use crate::project::ProjectId;
use crate::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use crate::provider::driver::runtime_binding::RuntimeBindingId;
use crate::provider::id::ProviderId;
use crate::repo::mount::RepoMountId;
use crate::session::convert::{SessionConvertRequest, SessionConvertResponse};
use crate::session::groups::SessionGroupId;
use crate::session::id::SessionId;
use crate::session::methods::{
    SessionEventSubscribeRequest, SessionPendingWorkingFolder, SessionState, SessionStreamFrame,
};
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::session::ownership::ConversationWriter;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;

mod creation;
mod fork;

pub use creation::{
    ChatBindingKind, ProjectBindingKind, ScratchSessionFailure, SessionBinding, SessionChatBinding,
    SessionCreateChatRequest, SessionCreateDefinitionRequest, SessionCreateProjectRequest,
    SessionCreateReadRequest, SessionCreateReadResponse, SessionCreateRequest,
    SessionCreateResponse, SessionLead, SessionProjectBinding, SessionRequestHead,
};
pub use fork::{
    SessionForkPreviewRequest, SessionForkPreviewResponse, SessionForkRequest, SessionForkResponse,
};

/// What a session is doing, as the daemon derives it: exactly one of five, and no client invents a
/// sixth. `waiting` is waiting on the person; `failed` is a session that died, kept apart from one
/// that finished (`done`).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum SessionActivity {
    /// Working.
    Running,
    /// Waiting on the person.
    Waiting,
    /// Finished.
    Done,
    /// Died.
    Failed,
    /// Neither working nor waiting.
    Idle,
}

/// How often the daemon republishes a quiet running or waiting session's entry.
pub const SESSION_ACTIVITY_RENEW_INTERVAL_MS: i64 = 15_000;
ts_constants! {
    /// How old a `running` or `waiting` reading may be before a reader stops believing it: three
    /// missed renewals, so a daemon that stopped publishing never leaves a row claiming work.
    pub const SESSION_ACTIVITY_STALE_AFTER_MS: i64 = 45_000;
}

/// The activity a reader shows at `now_ms` (milliseconds since the Unix epoch) for an entry whose
/// `activity` was renewed at `activity_renewed_at`: a `running` or `waiting` reading renewed longer
/// ago than [`SESSION_ACTIVITY_STALE_AFTER_MS`] reads as `idle`. Every other word stands as
/// published; a `failed` session never ages out of being failed.
pub fn session_activity_as_of(
    activity: SessionActivity,
    activity_renewed_at: &WireInstant,
    now_ms: i64,
) -> SessionActivity {
    if !matches!(
        activity,
        SessionActivity::Running | SessionActivity::Waiting
    ) {
        return activity;
    }
    match activity_renewed_at.unix_millisecond() {
        Some(renewed_ms) if now_ms - renewed_ms > SESSION_ACTIVITY_STALE_AFTER_MS => {
            SessionActivity::Idle
        }
        _ => activity,
    }
}

/// The line a session's row shows in place of its branch or document count while it trades
/// messages with another session: the other session and how many messages the two have traded
/// since the person last wrote in either.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionExchange {
    /// The other session.
    pub peer_session_id: SessionId,
    /// Its name.
    pub peer_name: FreeFormText<SESSION_NAME_MAX_LEN>,
    /// The messages traded.
    pub message_count: SafeInt<1>,
    /// The sender event identifying this exchange at the last counted message.
    pub latest_event_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
}

/// The group of its project a session sits in, named as the list draws it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionListGroup {
    /// The group.
    pub group_id: SessionGroupId,
    /// Its name.
    pub name: FreeFormText<SESSION_NAME_MAX_LEN>,
}

/// A session with damaged history opens read-only through its last readable event, if any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionListDamage {
    /// No event can be read.
    Damaged {},
    /// History up to this instant can still be read.
    Degraded {
        /// The time of the last readable event.
        #[garde(dive)]
        last_applied_at: WireInstant,
    },
}

/// Independent ownership, including an idle terminal, leaves desktop activity unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConversationStatus {
    /// Whether another writer holds the conversation or ownership is uncertain.
    pub writer: ConversationWriter,
    /// Present only for work, a wait or idleness reported by the independent client.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionActivity")]
    pub activity: Option<SessionActivity>,
}

/// Declares one arm of [`SessionListEntry`]: the members every row draws, then the arm's own.
macro_rules! session_list_entry_arm {
    ($(#[$attribute:meta])+ pub struct $name:ident { $($arm:tt)* }) => {
        $(#[$attribute])+
        pub struct $name {
            /// The session.
            pub session_id: SessionId,
            /// The session's disk, used when selecting local commands and helpers.
            #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
            #[schemars(with = "Place")]
            pub place: Option<Place>,
            /// The workflow whose unattended runs this session holds.
            #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
            #[schemars(with = "WorkflowDefinitionId")]
            pub workflow_definition_id: Option<WorkflowDefinitionId>,
            /// Its name; absent while untitled, when the row shows `firstMessagePreview`.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
            pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
            /// The first message's opening; absent before the first message.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
            pub first_message_preview: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
            /// Its lifecycle state; archived and closed sessions sit in the `Archived` group.
            pub state: SessionState,
            /// Present while a transfer makes this conversation read-only on this computer.
            #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
            pub frozen: bool,
            /// A create that never finished can still be deleted after an archive or close.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "True")]
            pub is_create_unfinished: Option<True>,
            /// Present only while the session needs a history recovery decision.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "SessionListDamage")]
            #[garde(dive)]
            pub history_damage: Option<Box<SessionListDamage>>,
            /// Present while desktop submissions to the same conversation must wait.
            #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::wire::present")]
            #[schemars(with = "ConversationStatus")]
            pub conversation: Option<ConversationStatus>,
            /// The row's state word.
            pub activity: SessionActivity,
            /// When the daemon last published `activity`.
            #[garde(dive)]
            pub activity_renewed_at: WireInstant,
            /// Present exactly while the session is pinned; pinned rows sit in pin order.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "WireInstant")]
            #[garde(dive)]
            pub pinned_at: Option<WireInstant>,
            /// Whether the person muted the session's notifications.
            pub muted: bool,
            /// Present while the session trades messages with another.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "SessionExchange")]
            pub exchange: Option<SessionExchange>,
            /// The age the row shows.
            #[garde(dive)]
            pub last_activity_at: WireInstant,
            /// When the session's current work started: present from its move to `running` from
            /// `done`, `failed` or `idle` until it next reads one of those, unchanged across a
            /// `waiting` reading inside it.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "WireInstant")]
            #[garde(dive)]
            pub work_started_at: Option<WireInstant>,
            $($arm)*
        }
    };
}

session_list_entry_arm! {
    /// A project session's row: its project, once known its branch, and its group while in one.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[schemars(inline)]
    #[garde(allow_unvalidated)]
    pub struct SessionListProjectEntry {
        /// The project.
        pub project_id: ProjectId,
        /// The current conversation this project can continue in the host terminal.
        /// The daemon checks the same binding and all active work again at launch.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "RuntimeBindingId")]
        pub terminal_binding_id: Option<RuntimeBindingId>,
        /// The branch the daemon holds for the session, so the row costs no git read.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<{ usize::MAX }>")]
        pub branch: Option<FreeFormText<{ usize::MAX }>>,
        /// The folder name for a linked worktree, absent at the project root.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<FILE_PATH_MAX_LEN>")]
        pub worktree_name: Option<FreeFormText<FILE_PATH_MAX_LEN>>,
        /// The original branch an app-created worktree was cut from.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "GitRefName")]
        pub worktree_base: Option<GitRefName>,
        /// The group it sits in.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionListGroup")]
        pub group: Option<SessionListGroup>,
    }
}

session_list_entry_arm! {
    /// A chat's row: its document count, the files in the chat's own folder, which the daemon
    /// keeps as they change so the row costs no folder walk. A chat sits in no group.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[schemars(inline)]
    #[garde(allow_unvalidated)]
    pub struct SessionListChatEntry {
        /// The files in the chat's folder; absent while the folder is being made.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SafeInt<0>")]
        pub document_count: Option<SafeInt<0>>,
    }
}

/// One row of the sessions list, everything the row draws from one feed so the list opens no
/// stream per session, split on `shape`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(tag = "shape", rename_all = "camelCase")]
pub enum SessionListEntry {
    /// A project session.
    Project(#[garde(dive)] SessionListProjectEntry),
    /// A chat.
    Chat(#[garde(dive)] SessionListChatEntry),
}

/// `session.subscribe`'s acknowledgment: the subscription, the first page of every session as it
/// stands, and `chatCount`, the chats in the live list as the daemon counts them, so no reader
/// counts. While `isComplete` is false the rest of the list follows as `page` changes, before any
/// other change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionSubscribeResponse {
    /// The subscription.
    pub subscription_id: SubscriptionId,
    /// The first page of sessions.
    #[garde(dive, custom(fits_one_page))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub sessions: Vec<SessionListEntry>,
    /// The chats in the live list.
    pub chat_count: SafeInt<0>,
    /// Whether the list is whole.
    pub is_complete: bool,
}

/// One change to the list after the acknowledgment, each carrying `chatCount` as it stands after
/// the change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionListChange {
    /// A further page of the opening list.
    Page {
        /// The sessions, at least one.
        #[garde(dive, custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        sessions: BoundedVec<SessionListEntry, 1, { usize::MAX }>,
        /// The chats in the live list.
        chat_count: SafeInt<0>,
        /// Whether the list is now whole.
        is_complete: bool,
    },
    /// An entry as it now stands.
    Upsert {
        /// The entry.
        #[garde(dive)]
        entry: Box<SessionListEntry>,
        /// Refresh the public webhook list for this session. No grant or credential is carried.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        webhooks_changed: Option<True>,
        /// The chats in the live list.
        chat_count: SafeInt<0>,
    },
    /// A session that has left the list, which only a purge does.
    Remove {
        /// The session.
        session_id: SessionId,
        /// The chats in the live list.
        chat_count: SafeInt<0>,
    },
}

/// Moves a project session's working folder to `path`: the folder of any worktree git lists for the
/// project's repository, or the repository's own checkout. Asking for the folder the session is
/// already in cancels a pending move, and a later request replaces a pending one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWorkingFolderUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// The folder.
    pub path: FilesystemPath,
}

/// When a working-folder move takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionWorkingFolderDisposition {
    /// The session moved now, or the request cleared a pending move.
    Applied,
    /// A run was live, and the move waits for it to end.
    Pending,
    /// The session moved to another workspace before the move was made, so it was dropped.
    Dropped,
}

/// The `session.workingFolder.update` result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWorkingFolderUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// When the move takes effect.
    pub disposition: SessionWorkingFolderDisposition,
    /// The folder.
    pub path: FilesystemPath,
}

/// The details of a `session.workingFolder.missing` refusal: the session, and on a send's refusal
/// either the mount whose own folder cannot be reached, which `repoMount.move` takes, or, while
/// that folder reads healthy, the folder itself as `session.workingFolder.update` takes it. A
/// chat's own folder is named by neither, since both refuse it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionWorkingFolderMissingDetails {
    /// The session.
    pub session_id: SessionId,
    /// The project's mount, present only on a send's refusal whose mount reads `unreachable`, and
    /// absent for a chat's own mount, which `repoMount.move` refuses.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RepoMountId")]
    pub repo_mount_id: Option<RepoMountId>,
    /// The project's own folder, present only on a send's refusal whose mount reads healthy;
    /// absent for a mount no longer stored.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FilesystemPath")]
    pub path: Option<FilesystemPath>,
}

/// The details of a `session.workingFolder.identityMismatch` refusal: the session, the mount that
/// `repoMount.reattach` and `repoMount.move` take, and whether its folder is still a repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionWorkingFolderIdentityMismatchDetails {
    /// The session.
    pub session_id: SessionId,
    /// The project's mount, absent for a chat's own mount, which `repoMount.reattach` and
    /// `repoMount.move` refuse.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RepoMountId")]
    pub repo_mount_id: Option<RepoMountId>,
    /// Whether git still answers for the folder; a re-attach needs a repository there.
    pub is_repository: bool,
}

/// The details of a `session.worktree.branchGone` refusal: the session, its branch, and the
/// project's own folder as `session.workingFolder.update` takes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionWorktreeBranchGoneDetails {
    /// The session.
    pub session_id: SessionId,
    /// The branch the tree was on.
    pub branch: GitRefName,
    /// The project's own folder.
    pub path: FilesystemPath,
}

/// A pending working-folder move the run boundary dropped because the tree it went to was
/// removed or deleted outside the app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionRemovedTreeMove {
    /// The folder the dropped move went to, the removed tree's.
    pub path: FilesystemPath,
}

/// The `session.pendingWorkingFolder.changed` payload: the move that waits for the session's run
/// to end, as `session.read`'s `pendingWorkingFolder` reads it after the change, so every window
/// of the session follows one value, and the move the run boundary dropped for a tree removed or
/// deleted outside the app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPendingWorkingFolderChangedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The move that waits now, or `null` when none does.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SessionPendingWorkingFolder>")]
    pub pending_working_folder: Option<SessionPendingWorkingFolder>,
    /// The move the run boundary dropped because the tree it went to was removed or deleted
    /// outside the app, present only on such a drop, whose `pendingWorkingFolder` is `null`.
    /// An in-app removal also reports the clear in `session.sweptToCheckout` when it moves
    /// this session back to the repository root.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionRemovedTreeMove")]
    pub removed_tree_move: Option<SessionRemovedTreeMove>,
}

/// The terminal pane's held read. The daemon answers once its sessions list or any session's agent
/// list moves past `afterRevision`, or after 10 s with nothing changed.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionOverviewReadRequest {
    /// The revision the pane last drew.
    pub after_revision: SafeInt<0>,
}

/// One agent under a session in the terminal pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionOverviewAgent {
    /// The agent's name.
    pub name: FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>,
    /// Its provider.
    pub provider: ProviderId,
    /// What it is doing.
    pub state: SessionActivity,
}

/// One session in the terminal pane; `title` is absent while the session is untitled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionOverviewSession {
    /// The session.
    pub id: SessionId,
    /// Its title.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub title: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Its lead's provider.
    pub provider: ProviderId,
    /// What it is doing.
    pub state: SessionActivity,
    /// Its agents.
    pub agents: Vec<SessionOverviewAgent>,
}

/// Whether Remote Control is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum RemoteControlState {
    /// On.
    On,
    /// Off.
    Off,
}

/// Remote Control as the terminal pane draws it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
pub struct SessionOverviewRemoteControl {
    /// Its state.
    pub state: RemoteControlState,
}

/// What the terminal pane draws: every session with its agents and Remote Control's state, read
/// from the projections behind `session.subscribe` and `agent.subscribe`. The next read sends
/// `revision` back as `afterRevision`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionOverviewReadResponse {
    /// The revision drawn.
    pub revision: SafeInt<0>,
    /// The sessions.
    pub sessions: Vec<SessionOverviewSession>,
    /// Remote Control.
    pub remote_control: SessionOverviewRemoteControl,
}

methods! {
    /// The session directory methods' wire contract: name, procedure type and types.
    pub const SESSION_DIRECTORY_METHOD_DESCRIPTORS = [
        /// Creates a session with its lead.
        SessionCreate = mutation "session.create" {
            mutating: true,
            params: SessionCreateRequest,
            result: SessionCreateResponse,
            refusals: [
                GitActionUnavailable,
                ProjectNotFound,
                RepoMountNotFound,
                SessionGroupRefused,
                AgentDefinitionNotFound,
                AgentDefinitionUnreadable,
                AgentDefinitionResolutionRefused,
                SessionChangeRefused,
                ProviderAccountNotRegistered,
                AgentProviderAxisInvalid,
                ProviderUnavailable,
                ProviderTimeout,
                ProviderCommandPathNotRunnable,
                SessionNotFound,
                WorkspaceModeUnsupported,
                WorkspaceRootUnavailable,
                RepoMountRootResolutionFailed,
                RepoMountOutsideTrustEnvelope,
            ],
        },
        /// Checks an earlier create without creating or activating a session.
        SessionCreateRead = query "session.create.read" {
            mutating: false,
            params: SessionCreateReadRequest,
            result: SessionCreateReadResponse,
            refusals: [SessionNotFound],
        },
        /// Follows the sessions list.
        SessionSubscribe = subscription "session.subscribe" {
            mutating: false,
            params: EmptyPayload,
            result: SessionSubscribeResponse,
            emission: SessionListChange,
            refusals: [],
        },
        /// Follows one session's events.
        SessionEventSubscribe = subscription "session.event.subscribe" {
            mutating: false,
            params: SessionEventSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: SessionStreamFrame,
            refusals: [SessionNotFound, SessionEventCursorUnresolvable],
        },
        /// Converts a chat to a project.
        SessionConvert = mutation "session.convert" {
            mutating: true,
            params: SessionConvertRequest,
            result: SessionConvertResponse,
            refusals: [
                SessionNotFound,
                SessionAlreadyClosed,
                SessionChangeRefused,
                SessionConversionRefused,
                SessionConversionIncomplete,
                RepoMountRootResolutionFailed,
                RepoMountAlreadyAttached,
            ],
        },
        /// Previews a fork without creating a worktree or contacting the provider.
        SessionForkPreview = query "session.fork.preview" {
            mutating: false,
            params: SessionForkPreviewRequest,
            result: SessionForkPreviewResponse,
            refusals: [SessionNotFound, SessionChangeRefused, SessionEventCursorUnresolvable, SessionWorkingFolderMissing],
        },
        /// Forks a session from a message.
        SessionFork = mutation "session.fork" {
            mutating: true,
            params: SessionForkRequest,
            result: SessionForkResponse,
            refusals: [
                SessionNotFound, SessionChangeRefused, SessionEventCursorUnresolvable, SessionWorkingFolderMissing,
                ProviderUnavailable, WorktreeCreateFailed, RepoMountNotFound, SessionCheckpointDamaged,
            ],
        },
        /// Moves a project session's working folder.
        SessionWorkingFolderUpdate = mutation "session.workingFolder.update" {
            mutating: true,
            params: SessionWorkingFolderUpdateRequest,
            result: SessionWorkingFolderUpdateResponse,
            refusals: [
                SessionNotFound,
                RepoMountManaged,
                SessionWorkingFolderMissing,
                RepoMountRootResolutionFailed,
                RepoMountOutsideTrustEnvelope,
                WorkspaceRootUnavailable,
                RepoMountNotFound,
                WorkspaceNotFound,
                WorkspacePreparationFailed,
            ],
        },
        /// The terminal pane's held read.
        SessionOverviewRead = query "session.overview.read" {
            mutating: false,
            params: SessionOverviewReadRequest,
            result: SessionOverviewReadResponse,
            refusals: [],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/directory",
    doc: "The session directory as a client reads and moves it: the live sessions list, creating, \
          converting and forking a session, moving its working folder and the details of the \
          refusals a lost one raises, and the terminal pane's overview.",
    definitions: &[
        Definition::read::<SessionActivity>(),
        Definition::read::<SessionExchange>(),
        Definition::read::<SessionListGroup>(),
        Definition::read::<SessionListDamage>(),
        Definition::read::<ConversationStatus>(),
        Definition::read::<SessionListEntry>(),
        Definition::read::<SessionSubscribeResponse>(),
        Definition::read::<SessionListChange>(),
        Definition::read::<SessionChatBinding>(),
        Definition::read::<SessionRequestHead>(),
        Definition::read::<SessionProjectBinding>(),
        Definition::read::<SessionBinding>(),
        Definition::read::<SessionLead>(),
        Definition::read::<SessionCreateRequest>(),
        Definition::read::<SessionCreateResponse>(),
        Definition::read::<ScratchSessionFailure>(),
        Definition::read::<SessionCreateReadRequest>(),
        Definition::read::<SessionCreateReadResponse>(),
        Definition::read::<SessionForkPreviewRequest>(),
        Definition::read::<SessionForkPreviewResponse>(),
        Definition::read::<SessionForkRequest>(),
        Definition::read::<SessionForkResponse>(),
        Definition::read::<SessionWorkingFolderUpdateRequest>(),
        Definition::read::<SessionWorkingFolderDisposition>(),
        Definition::read::<SessionWorkingFolderUpdateResponse>(),
        Definition::read::<SessionWorkingFolderMissingDetails>(),
        Definition::read::<SessionWorkingFolderIdentityMismatchDetails>(),
        Definition::read::<SessionWorktreeBranchGoneDetails>(),
        Definition::read::<SessionPendingWorkingFolderChangedPayload>(),
        Definition::read::<SessionOverviewReadRequest>(),
        Definition::read::<SessionOverviewAgent>(),
        Definition::read::<SessionOverviewSession>(),
        Definition::read::<RemoteControlState>(),
        Definition::read::<SessionOverviewReadResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&SESSION_DIRECTORY_METHOD_DESCRIPTORS],
};

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::{SessionActivity, session_activity_as_of};
    use crate::wire::instant::WireInstant;

    /// The table the client's directory suite reads too.
    const CASES: &str = include_str!("../../tests/fixtures/session/activity.json");

    /// One case: a published reading, when it was renewed, the reader's clock and what it shows.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct ActivityCase {
        note: String,
        activity: SessionActivity,
        activity_renewed_at: WireInstant,
        now_ms: i64,
        expected: SessionActivity,
    }

    #[test]
    fn a_stale_reading_ages_into_idle_as_the_client_ages_it() {
        let cases: Vec<ActivityCase> = serde_json::from_str(CASES).expect("the cases read");
        for case in cases {
            assert_eq!(
                session_activity_as_of(case.activity, &case.activity_renewed_at, case.now_ms),
                case.expected,
                "{}",
                case.note
            );
        }
    }
}

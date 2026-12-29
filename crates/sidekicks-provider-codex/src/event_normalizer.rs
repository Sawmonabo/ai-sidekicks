//! The Codex half of the driver's normalize boundary: every method the Codex service sends that the
//! daemon reads, with how the thread-frame router scopes it and what the driver does with it. A row
//! that emits names the session event it becomes; a row that reads states what reads it. It parses
//! no payload and touches no session state.
//!
//! Every other notification of the service's schema is opted out at `initialize`, so the service
//! never sends it; that list is the schema's notifications less this table's. A method outside the
//! table, or an opted-out notification that arrives anyway, is reported as a diagnostic once per
//! method on the connection, never dropped silently; a server request outside the table is
//! refused at the connection.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Map;
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::event_disposition::{NormalizedEventKind, resolve_adopted_event_target};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::thread_frame_router::{
    ThreadFrameFamilyClass, ThreadScopedFrameCapability,
};
use strum::VariantArray;

use crate::app_server_protocol::{
    ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD, ACCOUNT_LOGIN_COMPLETED_METHOD,
    ACCOUNT_RATE_LIMITS_UPDATED_METHOD, ATTESTATION_GENERATE_METHOD,
    AUTO_APPROVAL_REVIEW_STRICT_REVIEW_REQUIRED_METHOD, CONFIG_WARNING_METHOD,
    DEPRECATION_NOTICE_METHOD, ERROR_METHOD, GUARDIAN_WARNING_METHOD, HOOK_COMPLETED_METHOD,
    ITEM_AGENT_MESSAGE_DELTA_METHOD, ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD,
    ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD, ITEM_COMMAND_EXECUTION_OUTPUT_DELTA_METHOD,
    ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD,
    ITEM_COMMAND_EXECUTION_TERMINAL_INTERACTION_METHOD, ITEM_COMPLETED_METHOD,
    ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD, ITEM_PERMISSIONS_REQUEST_APPROVAL_METHOD,
    ITEM_PLAN_DELTA_METHOD, ITEM_REASONING_SUMMARY_PART_ADDED_METHOD,
    ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD, ITEM_REASONING_TEXT_DELTA_METHOD,
    ITEM_STARTED_METHOD, ITEM_TOOL_CALL_METHOD, ITEM_TOOL_REQUEST_USER_INPUT_METHOD,
    MCP_SERVER_ELICITATION_REQUEST_METHOD, MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD,
    MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD, MODEL_PROVIDER_AUTH_RECOVERY_COMPLETED_METHOD,
    MODEL_PROVIDER_AUTH_RECOVERY_STARTED_METHOD, MODEL_REROUTED_METHOD,
    MODEL_SAFETY_BUFFERING_UPDATED_METHOD, MODEL_VERIFICATION_METHOD, SERVER_NOTIFICATION_METHODS,
    SERVER_REQUEST_RESOLVED_METHOD, SKILLS_CHANGED_METHOD, THREAD_CLOSED_METHOD,
    THREAD_GOAL_CLEARED_METHOD, THREAD_GOAL_UPDATED_METHOD, THREAD_REALTIME_CLOSED_METHOD,
    THREAD_REALTIME_ERROR_METHOD, THREAD_REALTIME_ITEM_ADDED_METHOD,
    THREAD_REALTIME_ITEM_COMPLETED_METHOD, THREAD_REALTIME_ITEM_STARTED_METHOD,
    THREAD_REALTIME_ITEM_TRANSCRIPT_DELTA_METHOD, THREAD_REALTIME_OUTPUT_AUDIO_DELTA_METHOD,
    THREAD_REALTIME_SDP_METHOD, THREAD_REALTIME_STARTED_METHOD,
    THREAD_REALTIME_TRANSCRIPT_DELTA_METHOD, THREAD_REALTIME_TRANSCRIPT_DONE_METHOD,
    THREAD_SETTINGS_UPDATED_METHOD, THREAD_STARTED_METHOD, THREAD_STATUS_CHANGED_METHOD,
    THREAD_TOKEN_USAGE_UPDATED_METHOD, TURN_COMPLETED_METHOD, TURN_MODERATION_METADATA_METHOD,
    TURN_PLAN_UPDATED_METHOD, TURN_STARTED_METHOD, WARNING_METHOD,
    WINDOWS_WORLD_WRITABLE_WARNING_METHOD,
};

/// What every item frame's method starts with.
pub(crate) const CODEX_ITEM_METHOD_PREFIX: &str = "item/";

const CONNECTION: ThreadFrameFamilyClass = ThreadFrameFamilyClass::Connection;
const LIFECYCLE: ThreadFrameFamilyClass = ThreadFrameFamilyClass::Thread {
    capability: ThreadScopedFrameCapability::Lifecycle,
};
const CONTENT: ThreadFrameFamilyClass = ThreadFrameFamilyClass::Thread {
    capability: ThreadScopedFrameCapability::Content,
};
const USAGE: ThreadFrameFamilyClass = ThreadFrameFamilyClass::Thread {
    capability: ThreadScopedFrameCapability::Usage,
};
const ASK: ThreadFrameFamilyClass = ThreadFrameFamilyClass::Thread {
    capability: ThreadScopedFrameCapability::InteractiveRequest,
};

const VOICE_CALL_READING: &str = "a voice call's frames, routed by thread to that session's call";
const STREAMED_PROSE_READING: &str = "the item's prose, streamed as stored pieces of its message";
const AUTH_RECOVERY_READING: &str = "Codex recovering its own sign-in, written to the daemon's log";

// Each method by its text, built once; the key is untrusted text from the service.
static CODEX_INBOUND_METHOD_BY_TEXT: LazyLock<HashMap<&'static str, CodexInboundMethod>> =
    LazyLock::new(|| {
        CodexInboundMethod::VARIANTS
            .iter()
            .map(|inbound_method| (inbound_method.method(), *inbound_method))
            .collect()
    });

/// Every notification the service is asked never to send, sent as `optOutNotificationMethods` at
/// `initialize`: the service schema's notifications, in its order, less every one the table reads.
pub(crate) static CODEX_OPT_OUT_NOTIFICATION_METHODS: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| {
        SERVER_NOTIFICATION_METHODS
            .iter()
            .copied()
            .filter(|method| !is_read_notification(method))
            .collect()
    });

/// Which root a frame arrives on: a server request must be answered, a notification is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexFrameRoot {
    /// A request the service sends the daemon, which waits for its answer.
    ServerRequest,
    /// A notification the service sends the daemon.
    ServerNotification,
}

/// What the driver does with one method.
#[derive(Clone, Copy, Debug)]
enum CodexFrameReading {
    /// Emits the session event the normalized kind is adopted onto.
    Emits(NormalizedEventKind),
    /// Emits this session event, which no normalized kind names.
    EmitsEvent(SessionEventType),
    /// Read for the driver's own state or the daemon's log, never an event; says what reads it.
    Reads(&'static str),
}

/// One row of the table: the frame's root, its routing family and its reading.
#[derive(Clone, Copy, Debug)]
struct CodexFrameRow {
    root: CodexFrameRoot,
    family: ThreadFrameFamilyClass,
    reading: CodexFrameReading,
}

/// Every method the daemon reads from the Codex service, one variant each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, VariantArray)]
enum CodexInboundMethod {
    ItemToolCall,
    ItemToolRequestUserInput,
    McpServerElicitationRequest,
    ItemCommandExecutionRequestApproval,
    ItemFileChangeRequestApproval,
    ItemPermissionsRequestApproval,
    AttestationGenerate,
    AccountChatgptAuthTokensRefresh,
    ThreadStarted,
    TurnStarted,
    TurnCompleted,
    Error,
    ItemStarted,
    ItemCompleted,
    ModelRerouted,
    ModelSafetyBufferingUpdated,
    TurnPlanUpdated,
    ThreadSettingsUpdated,
    ThreadTokenUsageUpdated,
    ThreadClosed,
    ThreadStatusChanged,
    ServerRequestResolved,
    HookCompleted,
    SkillsChanged,
    ThreadGoalUpdated,
    ThreadGoalCleared,
    AccountLoginCompleted,
    McpServerOauthLoginCompleted,
    AccountRateLimitsUpdated,
    McpServerStartupStatusUpdated,
    GuardianWarning,
    AutoApprovalReviewStrictReviewRequired,
    ItemAutoApprovalReviewStarted,
    ItemAutoApprovalReviewCompleted,
    Warning,
    DeprecationNotice,
    ConfigWarning,
    TurnModerationMetadata,
    ModelVerification,
    ModelProviderAuthRecoveryStarted,
    ModelProviderAuthRecoveryCompleted,
    WindowsWorldWritableWarning,
    ThreadRealtimeStarted,
    ThreadRealtimeItemAdded,
    ThreadRealtimeItemStarted,
    ThreadRealtimeItemTranscriptDelta,
    ThreadRealtimeItemCompleted,
    ThreadRealtimeTranscriptDelta,
    ThreadRealtimeTranscriptDone,
    ThreadRealtimeOutputAudioDelta,
    ThreadRealtimeSdp,
    ThreadRealtimeError,
    ThreadRealtimeClosed,
    ItemAgentMessageDelta,
    ItemPlanDelta,
    ItemReasoningSummaryTextDelta,
    ItemReasoningSummaryPartAdded,
    ItemReasoningTextDelta,
    ItemCommandExecutionOutputDelta,
    ItemCommandExecutionTerminalInteraction,
}

/// A frame that becomes one session event. `normalized_kind` is `None` for an event no
/// normalized kind names (a goal's change, Codex's own reviewer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexEventEmission {
    /// The root the frame arrived on.
    pub(crate) root: CodexFrameRoot,
    /// The event's category, its type's own.
    pub(crate) category: EventCategory,
    /// The event's type.
    pub(crate) event_type: SessionEventType,
    /// The normalized kind the row names, if any.
    pub(crate) normalized_kind: Option<NormalizedEventKind>,
}

/// A frame the driver reads for its own state or the daemon's log, which becomes no event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexReadFrameDisposition {
    /// The root the frame arrived on.
    pub(crate) root: CodexFrameRoot,
    /// What reads it.
    pub(crate) reason: &'static str,
}

/// A frame's event, its reading, or the diagnostic it was routed to.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CodexFrameEmissionRoute {
    /// The frame becomes an event.
    Emit(CodexEventEmission),
    /// The frame is read and becomes no event.
    Read(CodexReadFrameDisposition),
    /// The frame went to the diagnostic branch, which logged this record unless its method was
    /// already reported on the connection.
    Diagnostic(DriverDiagnosticRecord),
}

// The one member of an elicitation's params the approval check reads.
#[derive(Deserialize)]
struct ElicitationParams {
    #[serde(rename = "_meta")]
    meta: Option<ElicitationMeta>,
}

#[derive(Deserialize)]
struct ElicitationMeta {
    codex_approval_kind: Option<String>,
}

impl CodexInboundMethod {
    fn from_method(method: &str) -> Option<Self> {
        CODEX_INBOUND_METHOD_BY_TEXT.get(method).copied()
    }

    // The method's text as the service's schema spells it.
    const fn method(self) -> &'static str {
        match self {
            Self::ItemToolCall => ITEM_TOOL_CALL_METHOD,
            Self::ItemToolRequestUserInput => ITEM_TOOL_REQUEST_USER_INPUT_METHOD,
            Self::McpServerElicitationRequest => MCP_SERVER_ELICITATION_REQUEST_METHOD,
            Self::ItemCommandExecutionRequestApproval => {
                ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD
            }
            Self::ItemFileChangeRequestApproval => ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD,
            Self::ItemPermissionsRequestApproval => ITEM_PERMISSIONS_REQUEST_APPROVAL_METHOD,
            Self::AttestationGenerate => ATTESTATION_GENERATE_METHOD,
            Self::AccountChatgptAuthTokensRefresh => ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD,
            Self::ThreadStarted => THREAD_STARTED_METHOD,
            Self::TurnStarted => TURN_STARTED_METHOD,
            Self::TurnCompleted => TURN_COMPLETED_METHOD,
            Self::Error => ERROR_METHOD,
            Self::ItemStarted => ITEM_STARTED_METHOD,
            Self::ItemCompleted => ITEM_COMPLETED_METHOD,
            Self::ModelRerouted => MODEL_REROUTED_METHOD,
            Self::ModelSafetyBufferingUpdated => MODEL_SAFETY_BUFFERING_UPDATED_METHOD,
            Self::TurnPlanUpdated => TURN_PLAN_UPDATED_METHOD,
            Self::ThreadSettingsUpdated => THREAD_SETTINGS_UPDATED_METHOD,
            Self::ThreadTokenUsageUpdated => THREAD_TOKEN_USAGE_UPDATED_METHOD,
            Self::ThreadClosed => THREAD_CLOSED_METHOD,
            Self::ThreadStatusChanged => THREAD_STATUS_CHANGED_METHOD,
            Self::ServerRequestResolved => SERVER_REQUEST_RESOLVED_METHOD,
            Self::HookCompleted => HOOK_COMPLETED_METHOD,
            Self::SkillsChanged => SKILLS_CHANGED_METHOD,
            Self::ThreadGoalUpdated => THREAD_GOAL_UPDATED_METHOD,
            Self::ThreadGoalCleared => THREAD_GOAL_CLEARED_METHOD,
            Self::AccountLoginCompleted => ACCOUNT_LOGIN_COMPLETED_METHOD,
            Self::McpServerOauthLoginCompleted => MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD,
            Self::AccountRateLimitsUpdated => ACCOUNT_RATE_LIMITS_UPDATED_METHOD,
            Self::McpServerStartupStatusUpdated => MCP_SERVER_STARTUP_STATUS_UPDATED_METHOD,
            Self::GuardianWarning => GUARDIAN_WARNING_METHOD,
            Self::AutoApprovalReviewStrictReviewRequired => {
                AUTO_APPROVAL_REVIEW_STRICT_REVIEW_REQUIRED_METHOD
            }
            Self::ItemAutoApprovalReviewStarted => ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD,
            Self::ItemAutoApprovalReviewCompleted => ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD,
            Self::Warning => WARNING_METHOD,
            Self::DeprecationNotice => DEPRECATION_NOTICE_METHOD,
            Self::ConfigWarning => CONFIG_WARNING_METHOD,
            Self::TurnModerationMetadata => TURN_MODERATION_METADATA_METHOD,
            Self::ModelVerification => MODEL_VERIFICATION_METHOD,
            Self::ModelProviderAuthRecoveryStarted => MODEL_PROVIDER_AUTH_RECOVERY_STARTED_METHOD,
            Self::ModelProviderAuthRecoveryCompleted => {
                MODEL_PROVIDER_AUTH_RECOVERY_COMPLETED_METHOD
            }
            Self::WindowsWorldWritableWarning => WINDOWS_WORLD_WRITABLE_WARNING_METHOD,
            Self::ThreadRealtimeStarted => THREAD_REALTIME_STARTED_METHOD,
            Self::ThreadRealtimeItemAdded => THREAD_REALTIME_ITEM_ADDED_METHOD,
            Self::ThreadRealtimeItemStarted => THREAD_REALTIME_ITEM_STARTED_METHOD,
            Self::ThreadRealtimeItemTranscriptDelta => THREAD_REALTIME_ITEM_TRANSCRIPT_DELTA_METHOD,
            Self::ThreadRealtimeItemCompleted => THREAD_REALTIME_ITEM_COMPLETED_METHOD,
            Self::ThreadRealtimeTranscriptDelta => THREAD_REALTIME_TRANSCRIPT_DELTA_METHOD,
            Self::ThreadRealtimeTranscriptDone => THREAD_REALTIME_TRANSCRIPT_DONE_METHOD,
            Self::ThreadRealtimeOutputAudioDelta => THREAD_REALTIME_OUTPUT_AUDIO_DELTA_METHOD,
            Self::ThreadRealtimeSdp => THREAD_REALTIME_SDP_METHOD,
            Self::ThreadRealtimeError => THREAD_REALTIME_ERROR_METHOD,
            Self::ThreadRealtimeClosed => THREAD_REALTIME_CLOSED_METHOD,
            Self::ItemAgentMessageDelta => ITEM_AGENT_MESSAGE_DELTA_METHOD,
            Self::ItemPlanDelta => ITEM_PLAN_DELTA_METHOD,
            Self::ItemReasoningSummaryTextDelta => ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD,
            Self::ItemReasoningSummaryPartAdded => ITEM_REASONING_SUMMARY_PART_ADDED_METHOD,
            Self::ItemReasoningTextDelta => ITEM_REASONING_TEXT_DELTA_METHOD,
            Self::ItemCommandExecutionOutputDelta => ITEM_COMMAND_EXECUTION_OUTPUT_DELTA_METHOD,
            Self::ItemCommandExecutionTerminalInteraction => {
                ITEM_COMMAND_EXECUTION_TERMINAL_INTERACTION_METHOD
            }
        }
    }

    fn row(self) -> CodexFrameRow {
        use CodexFrameReading::{Emits, EmitsEvent, Reads};
        match self {
            // Server requests. The approval methods are the approval card; a question and a tool
            // server's question are the questions card, Codex's own approval of a tool-server call
            // splitting off by its kind; `item/tool/call` is a daemon tool's call.
            Self::ItemToolCall => request(ASK, Emits(NormalizedEventKind::ToolStart)),
            Self::ItemToolRequestUserInput | Self::McpServerElicitationRequest => {
                request(ASK, Emits(NormalizedEventKind::UserInputRequest))
            }
            Self::ItemCommandExecutionRequestApproval
            | Self::ItemFileChangeRequestApproval
            | Self::ItemPermissionsRequestApproval => {
                request(ASK, Emits(NormalizedEventKind::ApprovalRequest))
            }
            Self::AttestationGenerate => request(
                CONNECTION,
                Reads("declined at negotiation, so it is refused on the transport"),
            ),
            Self::AccountChatgptAuthTokensRefresh => request(
                CONNECTION,
                Reads(
                    "answered on the transport by the renewer on the switching service, and \
                     refused on every other service",
                ),
            ),

            // A turn's life and its items.
            Self::ThreadStarted => {
                notification(LIFECYCLE, Emits(NormalizedEventKind::SubagentStatus))
            }
            Self::TurnStarted => notification(LIFECYCLE, Emits(NormalizedEventKind::TurnStart)),
            Self::TurnCompleted => {
                notification(LIFECYCLE, Emits(NormalizedEventKind::TurnComplete))
            }
            Self::Error => notification(LIFECYCLE, Emits(NormalizedEventKind::Error)),
            Self::ItemStarted => notification(CONTENT, Emits(NormalizedEventKind::ToolStart)),
            Self::ItemCompleted => notification(CONTENT, Emits(NormalizedEventKind::ToolComplete)),
            Self::ModelRerouted => notification(CONTENT, Emits(NormalizedEventKind::ModelRerouted)),
            Self::ModelSafetyBufferingUpdated => notification(
                LIFECYCLE,
                Reads("Codex's safety hold on a turn, shown live on the run's state stream"),
            ),
            Self::TurnPlanUpdated => notification(CONTENT, Reads("the turn's live task list")),
            Self::ThreadSettingsUpdated => notification(
                CONTENT,
                Reads("the thread's declared output speed and each run's settled one"),
            ),
            Self::ThreadTokenUsageUpdated => {
                notification(USAGE, Reads("metered by the usage accountant"))
            }
            Self::ThreadClosed => notification(
                LIFECYCLE,
                Reads(
                    "the service unloaded the conversation, which a move to another service \
                     waits for",
                ),
            ),
            Self::ThreadStatusChanged => notification(
                LIFECYCLE,
                Reads(
                    "a conversation gone idle, at which one a session moved off reads its \
                     running commands again",
                ),
            ),
            Self::ServerRequestResolved => notification(
                ASK,
                Reads("Codex settled a request itself, so its held answer is let go"),
            ),
            Self::HookCompleted => notification(
                CONTENT,
                Reads("a prompt the person's own hook blocked, refused at its turn's end"),
            ),
            Self::SkillsChanged => {
                notification(CONNECTION, Reads("the held command list is read again"))
            }
            Self::ThreadGoalUpdated => {
                notification(CONTENT, EmitsEvent(SessionEventType::SessionGoalUpdated))
            }
            Self::ThreadGoalCleared => {
                notification(CONTENT, EmitsEvent(SessionEventType::SessionGoalCleared))
            }
            // Detached sign-in connections use the same notification opt-outs as sessions.
            Self::AccountLoginCompleted => notification(
                CONNECTION,
                Reads("the account sign-in waits for its login ID on its own connection"),
            ),
            Self::McpServerOauthLoginCompleted => notification(
                CONNECTION,
                Reads("the tool server sign-in waits for its server on its own connection"),
            ),
            Self::AccountRateLimitsUpdated => notification(
                CONNECTION,
                Reads("the account's latest usage-limit reading, read when a turn fails"),
            ),
            Self::McpServerStartupStatusUpdated => notification(
                LIFECYCLE,
                Reads(
                    "a tool server's startup on the session's own conversation, reported to the \
                     session's status sink",
                ),
            ),

            // Codex's own reviewer.
            Self::GuardianWarning | Self::AutoApprovalReviewStrictReviewRequired => notification(
                CONTENT,
                EmitsEvent(SessionEventType::ApprovalReviewerFlagged),
            ),
            Self::ItemAutoApprovalReviewStarted => notification(
                CONTENT,
                Reads("a review's start, the window its reviewer's own requests are priced in"),
            ),
            Self::ItemAutoApprovalReviewCompleted => notification(
                CONTENT,
                EmitsEvent(SessionEventType::ApprovalReviewerDenied),
            ),

            // Notices: a warning and a deprecation are the provider's own warning, a config
            // warning a setting Codex ignored.
            Self::Warning | Self::DeprecationNotice | Self::ConfigWarning => {
                notification(CONNECTION, Emits(NormalizedEventKind::Notification))
            }
            Self::TurnModerationMetadata => notification(
                CONTENT,
                Reads("a moderation hint with no words, written to the daemon's log only"),
            ),
            Self::ModelVerification => notification(
                CONTENT,
                Reads("a notice no screen draws, written to the daemon's log"),
            ),
            Self::ModelProviderAuthRecoveryStarted | Self::ModelProviderAuthRecoveryCompleted => {
                notification(CONNECTION, Reads(AUTH_RECOVERY_READING))
            }
            Self::WindowsWorldWritableWarning => notification(
                CONNECTION,
                Reads("a Windows folder warning, written to the daemon's log"),
            ),

            // A voice call.
            Self::ThreadRealtimeStarted
            | Self::ThreadRealtimeItemAdded
            | Self::ThreadRealtimeItemStarted
            | Self::ThreadRealtimeItemTranscriptDelta
            | Self::ThreadRealtimeItemCompleted
            | Self::ThreadRealtimeTranscriptDelta
            | Self::ThreadRealtimeTranscriptDone
            | Self::ThreadRealtimeOutputAudioDelta
            | Self::ThreadRealtimeSdp
            | Self::ThreadRealtimeError
            | Self::ThreadRealtimeClosed => notification(CONTENT, Reads(VOICE_CALL_READING)),

            // Streamed pieces of what a completed item carries whole: the reply, its reasoning and
            // a plan stream as stored pieces of their message, a command's output to the
            // running-commands stream.
            Self::ItemAgentMessageDelta
            | Self::ItemPlanDelta
            | Self::ItemReasoningSummaryTextDelta => {
                notification(CONTENT, Reads(STREAMED_PROSE_READING))
            }
            Self::ItemReasoningSummaryPartAdded => notification(
                CONTENT,
                Reads("a summary boundary, applied only when its first text delta arrives"),
            ),
            Self::ItemReasoningTextDelta => notification(
                CONTENT,
                Reads("private reasoning, excluded from the transcript"),
            ),
            Self::ItemCommandExecutionOutputDelta => notification(
                CONTENT,
                Reads("a running command's live output, published to the running-commands stream"),
            ),
            Self::ItemCommandExecutionTerminalInteraction => notification(
                CONTENT,
                Reads(
                    "the agent's check of a running command's output, whose first moves the \
                     command to the background",
                ),
            ),
        }
    }
}

const fn request(family: ThreadFrameFamilyClass, reading: CodexFrameReading) -> CodexFrameRow {
    CodexFrameRow {
        root: CodexFrameRoot::ServerRequest,
        family,
        reading,
    }
}

const fn notification(family: ThreadFrameFamilyClass, reading: CodexFrameReading) -> CodexFrameRow {
    CodexFrameRow {
        root: CodexFrameRoot::ServerNotification,
        family,
        reading,
    }
}

/// The driver core's entry point onto the table for the frame whose method is `method`, for the
/// account `provider_account_id` names, `None` on a service no account owns. Never fails: a
/// method outside the table, or an opted-out notification that arrived anyway, is routed to a
/// diagnostic logged once per method on the connection `reports` belongs to, never forced into an
/// event or dropped.
pub(crate) fn resolve_codex_frame_emission_route(
    method: &str,
    provider_account_id: Option<ProviderAccountId>,
    reports: &mut OnceReportedDiagnostics,
) -> CodexFrameEmissionRoute {
    let Some(inbound_method) = CodexInboundMethod::from_method(method) else {
        let disposition_reason = if SERVER_NOTIFICATION_METHODS.contains(&method) {
            "a notification the connection opted out of arrived anyway; routed to the daemon \
             diagnostic branch, never silently dropped"
        } else {
            "wire method outside the Codex inbound table; routed to the daemon diagnostic branch, \
             never silently dropped and never forced into an event"
        };
        let record = DriverDiagnosticRecord {
            provider: super::DESCRIPTOR.provider_id(),
            provider_account_id,
            kind: DriverDiagnosticKind::UnmappedWireKind,
            raw_wire_type: Some(method.to_owned()),
            disposition_reason: disposition_reason.to_owned(),
            details: Map::new(),
        };
        reports.report(&record);
        return CodexFrameEmissionRoute::Diagnostic(record);
    };
    let row = inbound_method.row();
    match row.reading {
        CodexFrameReading::Emits(normalized_kind) => {
            let target = resolve_adopted_event_target(normalized_kind)
                .expect("every normalized kind the table names is adopted onto an event type");
            CodexFrameEmissionRoute::Emit(CodexEventEmission {
                root: row.root,
                category: target.category,
                event_type: target.event_type,
                normalized_kind: Some(normalized_kind),
            })
        }
        CodexFrameReading::EmitsEvent(event_type) => {
            CodexFrameEmissionRoute::Emit(CodexEventEmission {
                root: row.root,
                category: event_type.category(),
                event_type,
                normalized_kind: None,
            })
        }
        CodexFrameReading::Reads(reason) => {
            CodexFrameEmissionRoute::Read(CodexReadFrameDisposition {
                root: row.root,
                reason,
            })
        }
    }
}

/// The method's routing family for the thread-frame router: a connection-scoped family needs no
/// thread identity, a thread-scoped one demands one, and a method outside the table is `Unknown`,
/// never presumed connection-scoped.
pub(crate) fn classify_codex_frame_family_for_routing(method: &str) -> ThreadFrameFamilyClass {
    CodexInboundMethod::from_method(method).map_or(ThreadFrameFamilyClass::Unknown, |inbound| {
        inbound.row().family
    })
}

// Whether the table holds `method` as a notification it reads.
fn is_read_notification(method: &str) -> bool {
    CodexInboundMethod::from_method(method).is_some_and(|inbound_method| {
        inbound_method.row().root == CodexFrameRoot::ServerNotification
    })
}

/// The value Codex puts in an elicitation's `_meta.codex_approval_kind` when the elicitation is its
/// own approval of a tool-server call rather than the server's question.
const CODEX_TOOL_CALL_APPROVAL_KIND: &str = "mcp_tool_call";

/// Whether an elicitation, its params given as the service sent their JSON text, is Codex's own
/// approval of a tool-server call. Params that do not read as an object with that kind answer
/// `false`, so the elicitation reaches the person as the server's question.
pub(crate) fn is_codex_tool_call_approval_elicitation(params_json: &[u8]) -> bool {
    let params_text = decode_inbound_json(params_json);
    serde_json::from_str::<ElicitationParams>(&params_text).is_ok_and(|params| {
        params
            .meta
            .and_then(|meta| meta.codex_approval_kind)
            .is_some_and(|kind| kind == CODEX_TOOL_CALL_APPROVAL_KIND)
    })
}

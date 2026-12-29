//! Readers of a Codex thread's replies: the thread and where it stands, the reasoning effort and
//! the permission profile a start, resume or fork runs under, the instruction files and folder it
//! names, the turn a turn request names, and the `thread/read` of a thread's name, preview,
//! source, status, folder, whether it takes direct input and, for a helper, its nickname, role and
//! model, and of where it keeps its rollout file. Loaded direct-input helpers
//! need Codex's explicit permission. Cold replies can omit that capability.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_provider::driver::session_control::RequestedEffort;

use crate::app_server_protocol::{THREAD_READ_METHOD, THREAD_START_METHOD, ThreadReadParams};
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::errors::CodexError;
use crate::thread::ancestry::CodexInternalThread;
use crate::transport::connection::{
    CodexAppServerConnection, read_codex_given_text, read_codex_object, unreadable_reply,
};

// The source of a thread a person started with the `codex` command in a terminal.
const THREAD_TERMINAL_SOURCE: &str = "cli";

// Where a helper's source names the path of its task, which only a multi-agent v2 spawn gives.
const THREAD_SPAWN_PATH_POINTER: &str = "/subAgent/thread_spawn/agent_path";

/// A thread as a thread reply names it.
#[derive(Debug)]
pub(crate) struct CodexThreadView {
    /// The conversation’s saved choice of access program.
    pub(crate) daybreak_enabled: Option<bool>,
    /// The thread's id, never empty.
    pub(crate) id: String,
    /// The Codex session the thread belongs to.
    pub(crate) session_id: String,
    /// Where the thread stands on the service, `None` where the reply names no status it reads.
    pub(crate) status: Option<CodexThreadStatus>,
}

/// Where a thread stands on its service, as a thread reply's `status` names it.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum CodexThreadStatus {
    /// Not loaded: no turn of it runs.
    NotLoaded,
    /// Loaded, with no turn running.
    Idle,
    /// Loaded, but stopped by a failure of the service's own: no turn of it runs.
    SystemError,
    /// Loaded, with a turn running.
    Active,
}

/// Read the typed status on a `thread/status/changed` notification.
pub(crate) fn read_thread_status_change(params: &RawValue) -> Option<CodexThreadStatus> {
    #[derive(Deserialize)]
    struct StatusChange {
        status: CodexThreadStatus,
    }
    Some(read_codex_object::<StatusChange>(params.get())?.status)
}

// Each reader names only the member it reads, so a member of another type fails only its reader.
#[derive(Deserialize)]
struct ThreadReply {
    thread: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ModelReply {
    model: ProviderToken,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReasoningEffortReply {
    model: String,
    #[serde(deserialize_with = "read_applied_effort")]
    reasoning_effort: RequestedEffort,
}

/// A native null explicitly selects the model default. A missing field supplies no evidence.
pub(crate) fn read_applied_effort<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<RequestedEffort, D::Error> {
    Ok(Option::<ProviderToken>::deserialize(deserializer)?
        .map_or(RequestedEffort::ModelDefault, RequestedEffort::Level))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionProfileReply {
    active_permission_profile: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct SandboxReply {
    sandbox: Option<SandboxMembers>,
}

#[derive(Deserialize)]
struct SandboxMembers {
    #[serde(rename = "type")]
    sandbox_type: Option<String>,
}

/// The permission profile a thread runs under, as a start, resume or fork reply and a
/// `thread/settings/updated` notice each name it.
#[derive(Debug, Deserialize)]
pub(crate) struct ActivePermissionProfile {
    /// The profile's id, `None` where it names none.
    pub(crate) id: Option<String>,
}

/// Where a thread keeps its rollout file, as `thread/read` names it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CodexThreadFile {
    /// The worker's own source takes precedence over an incidental path.
    Internal(CodexInternalThread),
    /// At this path, which Codex may name before it writes the file.
    At(PathBuf),
    /// Nowhere, and never: an ephemeral thread, or one Codex holds neither loaded nor stored, which
    /// no listing or file will ever name.
    Never,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadPathsReply {
    instruction_sources: Option<Box<RawValue>>,
    cwd: Option<Box<RawValue>>,
}

/// The instruction files Codex loaded for a conversation and the folder it runs it in, as the
/// conversation's latest start, resume or fork reply named them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexThreadPaths {
    /// Each instruction file, `instructionSources`, in Codex's order and words; empty where the
    /// reply names none.
    pub(crate) instruction_sources: Vec<String>,
    /// The folder, `cwd`, `None` where the reply names none or a blank one.
    pub(crate) cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadMembers {
    daybreak_enabled: Option<bool>,
    id: Option<String>,
    session_id: Option<String>,
    status: Option<Box<RawValue>>,
}

// The members a `thread/read` reply's thread is read for, each on its own: `source` is a string or
// an object, so no one type reads it, and `canAcceptDirectInput` is `null` where Codex cannot say.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadReadingMembers {
    daybreak_enabled: Option<Box<RawValue>>,
    model_provider: Option<Box<RawValue>>,
    environments: Option<Box<RawValue>>,
    id: Option<Box<RawValue>>,
    name: Option<Box<RawValue>>,
    preview: Option<Box<RawValue>>,
    source: Option<Box<RawValue>>,
    ephemeral: Option<Box<RawValue>>,
    status: Option<Box<RawValue>>,
    cwd: Option<Box<RawValue>>,
    agent_nickname: Option<Box<RawValue>>,
    agent_role: Option<Box<RawValue>>,
    model: Option<Box<RawValue>>,
    can_accept_direct_input: Option<Box<RawValue>>,
}

/// A loaded thread's explicit selection, in the executor's path spelling.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadEnvironment {
    /// The registered environment.
    pub(crate) environment_id: String,
    /// The folder commands start in.
    pub(crate) cwd: String,
    /// The complete set of working roots for this environment.
    pub(crate) runtime_workspace_roots: Vec<String>,
}

/// A thread as `thread/read` names it, without its turns.
#[derive(Debug)]
pub(crate) struct CodexThreadReading {
    /// The stored Daybreak choice, if Codex reports one.
    pub(crate) daybreak_enabled: Option<bool>,
    /// The provider id recorded on this conversation.
    pub(crate) model_provider: Option<String>,
    /// A missing or unreadable selection cannot prove the executor of a live thread.
    pub(crate) environments: Option<Vec<ThreadEnvironment>>,
    /// The conversation the reply describes.
    pub(crate) id: Option<String>,
    /// The spawning conversation for a sub-agent, from the reported thread source.
    pub(crate) spawned_by: Option<String>,
    /// The name the thread was given, `None` where it has none or a blank one.
    pub(crate) name: Option<String>,
    /// The thread's preview, `None` where it has none or a blank one.
    pub(crate) preview: Option<String>,
    /// Whether a person typed the thread in a terminal: its source is `cli` and it is kept, unlike
    /// a helper's or a one-off run's.
    pub(crate) is_typed_in_terminal: bool,
    /// Where the thread stands on the service, `None` where the reply names no status it reads.
    pub(crate) status: Option<CodexThreadStatus>,
    /// The folder the thread runs in, `cwd`, `None` where it names none or a blank one.
    pub(crate) folder: Option<String>,
    /// A helper's nickname, `agentNickname`, `None` where it has none or a blank one.
    pub(crate) agent_nickname: Option<String>,
    /// The role a helper was started in, `agentRole`, `None` where it has none or a blank one.
    pub(crate) agent_role: Option<String>,
    /// The model the thread runs on, `None` where it names none or a blank one.
    pub(crate) model: Option<String>,
    /// A loaded model's current effort. Native null represents the model default.
    pub(crate) reasoning_effort: Option<RequestedEffort>,
    /// Whether Codex takes direct input to the thread, an approval of a reviewer's block among it:
    /// a loaded helper needs an explicit grant, a cold V1 helper can be resumed first.
    pub(crate) can_accept_direct_input: bool,
    /// The multi-agent tools a helper was started with; `V1` for a thread no v2 spawn started.
    pub(crate) multi_agent_version: CodexMultiAgentVersion,
}

impl CodexThreadReading {
    /// A live direct-input helper must still be in the selected phase on this
    /// exact thread. The provider reports V2 and V3 as ineligible.
    pub(crate) fn accepts_helper_input(&self, id: &str, status: CodexThreadStatus) -> bool {
        self.id.as_deref() == Some(id)
            && self.status == Some(status)
            && self.can_accept_direct_input
            && self.multi_agent_version == CodexMultiAgentVersion::V1
            && self.spawned_by.is_some()
    }
}

// A turn, read by its id.
#[derive(Deserialize)]
struct IdentifiedMember {
    id: Option<String>,
}

// `turn/start`'s reply, `{turn: {id}}`.
#[derive(Deserialize)]
struct TurnReply {
    turn: Option<Box<RawValue>>,
}

// `turn/steer`'s flat acknowledgement, `{turnId}`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SteerReply {
    turn_id: Option<String>,
}

/// The thread the `thread/read` reply `reply` names, or `None` when it carries no readable thread.
/// A member that does not read as its type reads as absent, never making the thread unreadable.
pub(crate) fn read_thread_reading(reply: &RawValue) -> Option<CodexThreadReading> {
    let data = read_codex_object::<ThreadReply>(reply.get())?.thread?;
    let thread = read_codex_object::<ThreadReadingMembers>(data.get())?;
    let source = thread
        .source
        .and_then(|source| serde_json::from_str::<Value>(source.get()).ok());
    let is_v2_spawn = source
        .as_ref()
        .and_then(|source| source.pointer(THREAD_SPAWN_PATH_POINTER))
        .is_some_and(Value::is_string);
    let ephemeral = thread
        .ephemeral
        .and_then(|ephemeral| serde_json::from_str::<bool>(ephemeral.get()).ok());
    let status = thread
        .status
        .and_then(|status| read_codex_object::<CodexThreadStatus>(status.get()));
    Some(CodexThreadReading {
        daybreak_enabled: thread
            .daybreak_enabled
            .and_then(|value| serde_json::from_str(value.get()).ok()),
        model_provider: thread
            .model_provider
            .and_then(|value| read_codex_given_text(&value)),
        environments: thread
            .environments
            .and_then(|rows| serde_json::from_str(rows.get()).ok()),
        id: thread.id.and_then(|id| read_codex_given_text(&id)),
        spawned_by: source
            .as_ref()
            .and_then(|source| source.pointer("/subAgent/thread_spawn/parent_thread_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned),
        name: thread.name.and_then(|name| read_codex_given_text(&name)),
        preview: thread
            .preview
            .and_then(|preview| read_codex_given_text(&preview)),
        is_typed_in_terminal: source.as_ref().and_then(Value::as_str)
            == Some(THREAD_TERMINAL_SOURCE)
            && ephemeral == Some(false),
        status,
        folder: thread.cwd.and_then(|cwd| read_codex_given_text(&cwd)),
        agent_nickname: thread
            .agent_nickname
            .and_then(|nickname| read_codex_given_text(&nickname)),
        agent_role: thread
            .agent_role
            .and_then(|role| read_codex_given_text(&role)),
        reasoning_effort: read_codex_object::<ReasoningEffortReply>(data.get())
            .map(|reply| reply.reasoning_effort),
        model: thread.model.and_then(|model| read_codex_given_text(&model)),
        can_accept_direct_input: thread
            .can_accept_direct_input
            .and_then(|answer| serde_json::from_str::<bool>(answer.get()).ok())
            .unwrap_or(
                !is_v2_spawn
                    && !matches!(
                        status,
                        Some(CodexThreadStatus::Idle | CodexThreadStatus::Active)
                    ),
            ),
        multi_agent_version: if is_v2_spawn {
            CodexMultiAgentVersion::V2
        } else {
            CodexMultiAgentVersion::V1
        },
    })
}

/// The multi-agent tools the helper a reply's thread names was started with, as
/// [`read_thread_reading`] reads them from a `thread/read` or a `thread/resume` reply; `V1` for a
/// reply that carries no readable thread.
pub(crate) fn read_codex_multi_agent_version(reply: &RawValue) -> CodexMultiAgentVersion {
    read_thread_reading(reply).map_or(CodexMultiAgentVersion::V1, |reading| {
        reading.multi_agent_version
    })
}

/// Reads `thread_id` through `thread/read` without its turns, waiting at most `timeout`. Answers
/// `None` when the reply carries no readable thread; fails as the request does.
pub(crate) async fn request_thread_reading(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    timeout: Duration,
) -> Result<Option<CodexThreadReading>, CodexError> {
    let reply = connection
        .request_within(
            THREAD_READ_METHOD,
            &ThreadReadParams {
                thread_id: thread_id.to_owned(),
                include_turns: Some(false),
            },
            timeout,
        )
        .await?;
    Ok(read_thread_reading(&reply))
}

/// The provider's thread and rollout file in a start, fork or resume answer.
pub(crate) fn read_thread_file(reply: &RawValue) -> Option<(String, PathBuf)> {
    #[derive(Deserialize)]
    struct Rollout {
        id: String,
        path: PathBuf,
    }
    let reply = read_codex_object::<ThreadReply>(reply.get())?.thread?;
    let rollout = read_codex_object::<Rollout>(reply.get())?;
    Some((rollout.id, rollout.path))
}

/// Where `thread_id` keeps its rollout file, read through `thread/read` without its turns. Codex's
/// refusal for a thread it holds neither loaded nor stored answers [`CodexThreadFile::Never`];
/// fails as the request fails otherwise, and with `CodexError::Transport` for a reply whose thread
/// does not read or names its path as neither text nor null.
pub(crate) async fn request_thread_file(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<CodexThreadFile, CodexError> {
    let params = ThreadReadParams {
        thread_id: thread_id.to_owned(),
        include_turns: Some(false),
    };
    let reply = match connection.request(THREAD_READ_METHOD, &params).await {
        Ok(reply) => reply,
        Err(error) if error.is_absent_thread(thread_id) => return Ok(CodexThreadFile::Never),
        Err(error) => return Err(error),
    };
    let thread = read_codex_object::<ThreadReply>(reply.get())
        .and_then(|reply| reply.thread)
        .and_then(|thread| read_codex_object::<Map<String, Value>>(thread.get()));
    if let Some(thread) = &thread
        && thread.get("id").and_then(Value::as_str) == Some(thread_id)
        && let Some(worker) = CodexInternalThread::read(
            thread.get("threadSource").and_then(Value::as_str),
            thread.get("parentThreadId").and_then(Value::as_str),
        )
    {
        return Ok(CodexThreadFile::Internal(worker));
    }
    let path = thread.and_then(|thread| thread.get("path").cloned());
    match path {
        Some(Value::String(path)) => Ok(CodexThreadFile::At(PathBuf::from(path))),
        Some(Value::Null) => Ok(CodexThreadFile::Never),
        _ => Err(CodexError::Transport {
            detail: format!(
                "The Codex app-server \"{THREAD_READ_METHOD}\" response named no readable path."
            ),
            cause: None,
        }),
    }
}

/// Reads the thread from the `method` reply `reply`. Fails with `CodexError::Transport` naming
/// `method` when the reply carries no readable thread or one with no id or no session id.
pub(crate) fn read_thread(reply: &RawValue, method: &str) -> Result<CodexThreadView, CodexError> {
    let thread = read_codex_object::<ThreadReply>(reply.get())
        .and_then(|reply| reply.thread)
        .and_then(|thread| read_codex_object::<ThreadMembers>(thread.get()))
        .ok_or_else(|| CodexError::Transport {
            detail: format!(
                "The Codex app-server \"{method}\" response carried no readable thread."
            ),
            cause: None,
        })?;
    let valid = |id: &String| !id.is_empty() && id.trim() == id;
    let (Some(id), Some(session_id)) = (thread.id.filter(valid), thread.session_id.filter(valid))
    else {
        return Err(CodexError::Transport {
            detail: format!(
                "The Codex app-server \"{method}\" response carried an unusable thread identity."
            ),
            cause: None,
        });
    };
    let status = thread
        .status
        .and_then(|status| read_codex_object::<CodexThreadStatus>(status.get()));
    Ok(CodexThreadView {
        daybreak_enabled: thread.daybreak_enabled,
        id,
        session_id,
        status,
    })
}

/// The instruction files and folder a start, resume or fork reply names. A member that does not
/// read as its type reads as absent: no files, no folder.
pub(crate) fn read_thread_paths(reply: &RawValue) -> CodexThreadPaths {
    let Some(paths) = read_codex_object::<ThreadPathsReply>(reply.get()) else {
        return CodexThreadPaths::default();
    };
    CodexThreadPaths {
        instruction_sources: paths
            .instruction_sources
            .and_then(|sources| serde_json::from_str::<Vec<String>>(sources.get()).ok())
            .unwrap_or_default(),
        cwd: paths.cwd.and_then(|cwd| read_codex_given_text(&cwd)),
    }
}

/// A native start must name the model before its first turn can select a mode.
/// An unreadable optional effort does not invalidate the model.
pub(crate) fn read_started_model(reply: &RawValue) -> Result<ProviderToken, CodexError> {
    read_codex_object::<ModelReply>(reply.get())
        .map(|reply| reply.model)
        .ok_or_else(|| unreadable_reply(THREAD_START_METHOD))
}

/// The effort a start, resume or fork declares for this model. A loaded thread
/// can still report the previous model when Codex ignored the resume overrides.
pub(crate) fn read_thread_reasoning_effort(
    reply: &RawValue,
    model: &str,
) -> Option<RequestedEffort> {
    read_codex_object::<ReasoningEffortReply>(reply.get())
        .filter(|reply| reply.model == model)
        .map(|reply| reply.reasoning_effort)
}

/// Checks that a start, resume or fork reply names `requested_profile` as the permission profile
/// it runs under. Fails with `CodexError::Transport` naming `method` when it names none or
/// another: a conversation never runs without the level it was given.
pub(crate) fn assert_active_permission_profile(
    reply: &RawValue,
    requested_profile: &str,
    method: &str,
) -> Result<(), CodexError> {
    let active_profile = read_thread_permission_profile(reply);
    if active_profile.as_deref() == Some(requested_profile) {
        return Ok(());
    }
    Err(CodexError::Transport {
        detail: format!(
            "The Codex app-server \"{method}\" reply did not run the conversation under the \
             permission profile it was given (asked for {requested_profile}, running under {}).",
            active_profile.as_deref().unwrap_or("none")
        ),
        cause: None,
    })
}

/// The permission profile a start, resume or fork reply names the conversation running under;
/// `None` where it names none, as for a conversation on Codex's older sandbox keys.
pub(crate) fn read_thread_permission_profile(reply: &RawValue) -> Option<String> {
    read_codex_object::<PermissionProfileReply>(reply.get())
        .and_then(|reply| reply.active_permission_profile)
        .and_then(|profile| read_active_permission_profile(&profile))
}

/// The kind of sandbox a start, resume or fork reply names the conversation running in, as Codex
/// words it (`readOnly`, `workspaceWrite`, `dangerFullAccess`); `None` where it names none.
pub(crate) fn read_thread_sandbox_type(reply: &RawValue) -> Option<String> {
    read_codex_object::<SandboxReply>(reply.get())
        .and_then(|reply| reply.sandbox)
        .and_then(|sandbox| sandbox.sandbox_type)
}

/// The turn a `turn/steer` acknowledgement names, or `None`. Never fails, unlike
/// [`read_turn_id`]: an ack that names no turn is an acknowledgement without evidence, not a
/// transport fault.
pub(crate) fn read_steered_turn_id(reply: &RawValue) -> Option<String> {
    read_codex_object::<SteerReply>(reply.get())
        .and_then(|reply| reply.turn_id)
        .filter(|turn_id| !turn_id.is_empty())
}

/// The id of the active profile `profile` holds, `None` where it is unreadable or names none.
pub(crate) fn read_active_permission_profile(profile: &RawValue) -> Option<String> {
    read_codex_object::<ActivePermissionProfile>(profile.get()).and_then(|profile| profile.id)
}

/// Reads the id of the turn the `method` reply `reply` names. Fails with `CodexError::Transport`
/// naming `method` when it carries none.
pub(crate) fn read_turn_id(reply: &RawValue, method: &str) -> Result<String, CodexError> {
    read_codex_object::<TurnReply>(reply.get())
        .and_then(|reply| reply.turn)
        .and_then(|turn| read_codex_object::<IdentifiedMember>(turn.get()))
        .and_then(|turn| turn.id)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| CodexError::Transport {
            detail: format!("The Codex app-server \"{method}\" response carried no turn id."),
            cause: None,
        })
}

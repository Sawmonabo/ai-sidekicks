//! What every Claude Code process of a session is started with, kept on the live session so a
//! rewind or a relaunch starts its next process from the same legs instead of guessing them.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::driver::callback_tool::{CallbackToolDispatcher, SessionCallbacks};
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::session_control::{
    RequestedEffort, SessionToolServer, SubagentPolicy,
};
use sidekicks_provider::run::posture::CredentialDenyPath;

use crate::account::ClaudeSessionAccount;
use crate::delivery::commands::ClaudeCommandChannel;
use crate::spawn::settings::ClaudeSessionAdvisor;

/// The legs a session's process is started with.
#[derive(Clone)]
pub(crate) struct ClaudeSpawnBoundLegs {
    /// Local transcript reference for the recipient's lead hook and its relaunches.
    pub(crate) planning_transcript: Option<sidekicks_provider::hand_over::PlanningTranscript>,
    /// Original host registration of the account supplying this process's sign-in.
    pub(crate) payer: ClaudeSessionAccount,
    /// The attached project of the selected checkout. A detached folder cannot share notes.
    pub(crate) project_id: Option<sidekicks_contracts::project::ProjectId>,
    /// The distribution where this process and its files live.
    pub(crate) guest: Option<std::sync::Arc<sidekicks_provider::wsl::GuestHome>>,
    /// The latest revision accepted by the running process, inherited by its copies and forks.
    pub(crate) skill_pack:
        Arc<std::sync::Mutex<Arc<sidekicks_provider::driver::session_pack::SkillPack>>>,
    /// The fixed configuration of an agent working apart from the session's lead.
    pub(crate) agent:
        Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentRunSettings>>,
    /// Saved configuration for the agent leading this process.
    pub(crate) agent_settings: Option<sidekicks_provider::driver::agent_run::AgentSettings>,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The session's model. An unpicked first launch omits the preview and replaces it with
    /// the process's own model before adopting these legs.
    pub(crate) model: String,
    /// The effort the session asked for: a level is passed as `--effort`; the model's default and
    /// `None` pass none.
    pub(crate) effort: Option<RequestedEffort>,
    /// How the session may touch the machine; left out, a process would start unsandboxed.
    pub(crate) execution_posture: Option<ExecutionPosture>,
    /// The folder the process runs in; a resume by id from any other folder continues the same
    /// conversation, whose file stays under the folder it started in.
    pub(crate) working_directory: PathBuf,
    /// The repository's git folder, the common one for a linked worktree; `None` outside one.
    pub(crate) git_common_folder: Option<PathBuf>,
    /// Complete callback catalog before admission. Even a withheld name shadows a server.
    pub(crate) callback_tools: Option<SessionCallbacks>,
    /// The session's helper policy.
    pub(crate) subagent_policy: Option<SubagentPolicy>,
    /// The person's compaction bound for Claude Code, which a relaunch repeats; `None` leaves
    /// Claude Code's own point.
    pub(crate) auto_compact_percent: Option<CompactionSetting>,
    /// The session's own set of tool servers as the daemon passed it; a resume that names another
    /// set starts a new process.
    pub(crate) tool_servers: Vec<SessionToolServer>,
    /// The JSON Schema the final output must meet.
    pub(crate) output_schema: Option<Map<String, Value>>,
    /// Present only when the callback registry admitted this spawn.
    pub(crate) on_callback_tool_call: Option<CallbackToolDispatcher>,
    /// Receives each tool server's status.
    pub(crate) on_mcp_server_status: Option<McpServerStatusProducer>,
    /// The curated credential paths, canonical and absolute, denied to every file tool.
    pub(crate) credential_deny_paths: Vec<CredentialDenyPath>,
    /// An app directory selected independently of the account or provider's own key.
    pub(crate) project_notes: Option<Arc<sidekicks_provider::account::memory_import::ProjectNotes>>,
    /// The executing machine's executable store. Commands may read it but never change it.
    pub(crate) tools_folder: PathBuf,
    /// Both spellings of the shared notes folder, retained for sandbox denials even when off.
    pub(crate) memory_folders: Vec<PathBuf>,
    /// Each spelling of the working folder, whose files an agent edits at Sandboxed.
    pub(crate) working_folders: Vec<PathBuf>,
    /// Every provider's background work, denied written plainly at the levels that never ask.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// The process's whole environment.
    pub(crate) spawn_environment: Vec<(String, String)>,
    /// The session's advisor.
    pub(crate) advisor: ClaudeSessionAdvisor,
    /// The session's own output style, `None` where Claude Code's own setting holds.
    pub(crate) output_style: Option<String>,
    /// The session's `Auto memory` switch, `None` where never set; set, the process starts with it
    /// in its settings and without the inherited auto-memory variable.
    pub(crate) auto_memory: Option<bool>,
    /// The person's language setting applied to this session's replies and naming.
    pub(crate) language: Option<String>,
    /// The command channel the session process's commands reach the daemon through; `None` for
    /// a process that runs no session's commands, or where none opened.
    pub(crate) command_channel: Option<Arc<ClaudeCommandChannel>>,
    /// Whether the process's git and ssh may ask for a credential, through the command channel
    /// where one opened; a side question's copy asks no one, so such a question fails at once.
    pub(crate) can_ask_for_credentials: bool,
    /// Whether the process continues an interrupted turn, which it starts before its
    /// `initialize` answers.
    pub(crate) continues_interrupted_turn: bool,
}

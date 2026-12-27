//! Keep the session's memory files, store folders, tool names, auto-memory answer and hooks
//! from Claude Code's own reports until the session closes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{SessionAutoMemoryReading, SessionHookListResponse};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use crate::run::start::ClaudeRunStart;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::hook_listing::read_claude_hook_listing;
use crate::session::ignored_settings::{
    ClaudeSettingsReport, blocking_memory_policy, read_claude_settings_report,
};
use crate::session::memory::{ClaudeMemoryLaunch, read_claude_memory_dialog};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
use crate::session::transport::control::{ClaudeControlRequest, ClaudeSettingsReply};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

const PROJECT_VARIABLES: [&str; 2] = [
    "CLAUDE_CODE_PROJECT_DIR_NAME",
    "CLAUDE_CODE_REMOTE_MEMORY_DIR",
];

impl ClaudeSpawnBoundLegs {
    /// Keep custom project keys and remote stores under native ownership.
    pub(crate) fn default_project_home(&self) -> Option<PathBuf> {
        self.project_id?;
        if PROJECT_VARIABLES.iter().any(|name| {
            self.path_rules()
                .environment_value(&self.spawn_environment, name)
                .is_some()
        }) {
            return None;
        }
        self.config_folder()
    }
}

/// The dialog and policy of one process at one settings revision.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeMemoryAnswer {
    reading: SessionAutoMemoryReading,
    auto_folder: Option<PathBuf>,
    managed: Option<bool>,
    default_directory: bool,
}

impl ClaudeMemoryAnswer {
    /// Keep policy and the effective answer on the same process and settings revision.
    pub(crate) async fn from_settings(
        channel: &dyn ClaudeProcessChannel,
        session_id: SessionId,
        settings: &ClaudeSettingsReply,
    ) -> (Option<ClaudeSettingsReport>, Self) {
        if !settings
            .sources
            .as_ref()
            .is_some_and(serde_json::Value::is_array)
        {
            return (None, Self::unread());
        }
        let report = read_claude_settings_report(settings);
        let mut memory = Self::ask(channel, session_id, report.managed_memory).await;
        memory.default_directory = settings
            .effective
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .is_some_and(|settings| {
                !settings.contains_key("autoMemoryDirectory")
                    && settings.get("env").is_none_or(|env| {
                        env.as_object().is_some_and(|env| {
                            !PROJECT_VARIABLES.iter().any(|name| env.contains_key(*name))
                        })
                    })
            });
        (Some(report), memory)
    }

    /// The dialog includes environment, model and safe-mode restrictions absent from settings.
    /// A missing or refused answer gives no file access.
    pub(crate) async fn ask(
        channel: &dyn ClaudeProcessChannel,
        session_id: SessionId,
        managed: Option<bool>,
    ) -> Self {
        let (reading, auto_folder) = match channel
            .send_control_request(ClaudeControlRequest::GetMemoryDialog {})
            .await
        {
            Ok(answer) => read_claude_memory_dialog(answer.response.as_deref()),
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session_id,
                    "the memory dialog read",
                    &error,
                );
                read_claude_memory_dialog(None)
            }
        };
        Self {
            reading,
            managed,
            auto_folder,
            default_directory: false,
        }
    }

    /// No confirmed answer for this process.
    pub(crate) fn unread() -> Self {
        Self {
            reading: read_claude_memory_dialog(None).0,
            auto_folder: None,
            default_directory: false,
            managed: None,
        }
    }

    /// A positive answer can grant the app's folders only within the managed policy.
    fn grants_memory(&self) -> bool {
        self.managed != Some(false)
            && matches!(
                self.reading,
                SessionAutoMemoryReading::Read { enabled: true, .. }
            )
    }

    /// The provider names the default project key. It never names the app destination.
    pub(crate) fn launch(&self, config: Option<&Path>) -> ClaudeMemoryLaunch {
        let agents = self.grants_memory();
        let project = agents
            && self.default_directory
            && config
                .zip(self.auto_folder.as_deref())
                .is_some_and(|(config, path)| {
                    path.file_name().is_some_and(|name| name == "memory")
                        && path.parent().is_some_and(|key| {
                            key.file_name().is_some()
                                && key.parent() == Some(config.join("projects").as_path())
                        })
                });
        ClaudeMemoryLaunch { agents, project }
    }

    /// The process must have accepted the selected directory before receiving a grant.
    pub(crate) fn grants_for(&self, legs: &ClaudeSpawnBoundLegs) -> bool {
        self.grants_memory()
            && legs
                .project_notes
                .as_ref()
                .is_none_or(|notes| self.auto_folder.as_deref() == Some(notes.folder()))
    }

    // A saved preference waits for its restriction to lift. It cannot be promised for the
    // next turn merely because the launched switch and the preference differ.
    fn blocks_switch(&self, requested: bool) -> bool {
        blocking_memory_policy(self.managed, requested).is_some()
            || matches!(self.reading, SessionAutoMemoryReading::Read {
                enabled, can_change: false, ..
            } if enabled != requested)
    }

    // Notes already in the agent prompt can only be removed by a fresh launch.
    fn check_prompt(&self, live: &LiveClaudeSession) {
        let legs = &live.spawn_bound_legs;
        if legs.auto_memory == Some(false) {
            return;
        }
        let agents =
            legs.uses_agent_memory() && self.grants_memory() != legs.has_active_agent_memory();
        let project = if legs.project_notes.is_some() {
            !self.grants_for(legs)
        } else {
            self.launch(legs.default_project_home().as_deref()).project
        };
        if agents || project {
            live.launch_held.require_relaunch_before_next_turn();
        }
    }
}

/// Replacing the sender invalidates old replies and permissions queued at the pipe.
pub(crate) type ClaudeMemoryRead = watch::Receiver<Option<ClaudeMemoryAnswer>>;

/// The memory a session's last process and its last context read showed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeKeptMemory {
    /// The memory files the last context read named.
    pub(crate) files: Vec<FilesystemPath>,
    /// The memory store folders the last `system/init` named.
    pub(crate) stores: Vec<FilesystemPath>,
    /// Claude Code's own `Auto memory` answer from the last process; never `listedAtNextStart`.
    pub(crate) auto_memory: SessionAutoMemoryReading,
    /// The launch value, kept apart from what Claude Code reports it can use.
    pub(crate) applied_switch: Option<bool>,
    /// A session choice that needs a fresh process at the next turn.
    pub(crate) pending_switch: Option<bool>,
}

/// The hooks a session's last process listed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ClaudeKeptHookListing {
    /// No process since the daemon started.
    NoProcess,
    /// The last process listed nothing the daemon could read.
    Unread,
    /// Its listing.
    Listed(SessionHookListResponse),
}

// What one session's last process showed.
struct ClaudeKeptInspection {
    process: ProviderProcessIdentity,
    admission: Weak<()>,
    payer: ProviderAccountId,
    moved: watch::Receiver<()>,
    tool_names: Vec<String>,
    files: Vec<FilesystemPath>,
    stores: Vec<FilesystemPath>,
    applied_switch: Option<bool>,
    pending_switch: Option<bool>,
    /// The last process's `Auto memory` answer, `None` while it is under way.
    auto_memory: watch::Sender<Option<ClaudeMemoryAnswer>>,
    /// The last process's listing, `None` while it is under way; never `NoProcess`.
    hook_listing: watch::Sender<Option<ClaudeKeptHookListing>>,
}

impl ClaudeKeptInspection {
    fn actionable_switch(&self) -> Option<bool> {
        self.pending_switch.filter(|requested| {
            self.auto_memory
                .borrow()
                .as_ref()
                .is_some_and(|answer| !answer.blocks_switch(*requested))
        })
    }

    fn awaiting_memory(&self, live: &LiveClaudeSession) -> bool {
        self.auto_memory.borrow().is_none()
            && (self.pending_switch.is_some()
                || live.uses_memory_grants()
                || live.spawn_bound_legs.uses_agent_memory()
                || live.spawn_bound_legs.project_id.is_some()
                    && live.spawn_bound_legs.auto_memory != Some(false))
    }

    fn belongs_to(&self, live: &LiveClaudeSession) -> bool {
        self.process == live.process_identity
            && self.admission.strong_count() > 0
            && live.process_exit.get().is_none()
    }
}

/// What each Claude Code session's processes showed the inspector, in memory until the session
/// closes or is purged.
#[derive(Default)]
pub(crate) struct ClaudeInspectorReads {
    sessions: Mutex<HashMap<SessionId, ClaudeKeptInspection>>,
}

impl ClaudeInspectorReads {
    /// Start a new process's readings without carrying file or store names across a switch.
    pub(crate) fn keep_spawn(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        sources: &Arc<ClaudeSpawnSources>,
        memory: ClaudeMemoryAnswer,
    ) {
        {
            let mut sessions = lock(&self.sessions);
            let moved = live
                .account
                .watch_admission()
                .expect("a live session has a payer");
            let (payer, admission) = live
                .account
                .admission()
                .expect("a live session has a payer");
            // The replaced entry's senders drop here, which ends a read waiting on its answers.
            sessions.insert(
                live.session_id,
                ClaudeKeptInspection {
                    process: live.process_identity,
                    admission,
                    payer,
                    moved,
                    tool_names: Vec::new(),
                    files: Vec::new(),
                    stores: Vec::new(),
                    applied_switch: live.spawn_bound_legs.auto_memory,
                    pending_switch: None,
                    auto_memory: watch::Sender::new(Some(memory)),
                    hook_listing: watch::Sender::new(None),
                },
            );
        }
        let reads = Arc::clone(self);
        let live = Arc::clone(live);
        let sources = Arc::clone(sources);
        tokio::spawn(async move {
            reads.list_hooks(&live, &sources, false).await;
        });
    }

    /// The existing start boundary also applies a switch that changes launch-only settings.
    pub(crate) fn needs_memory_relaunch(&self, live: &LiveClaudeSession) -> bool {
        lock(&self.sessions)
            .get(&live.session_id)
            .is_some_and(|kept| kept.belongs_to(live) && kept.actionable_switch().is_some())
    }

    /// Set or restore this process's pending launch. A replacement keeps its own launch state.
    pub(crate) fn set_pending_memory(
        &self,
        live: &LiveClaudeSession,
        switch: Option<bool>,
    ) -> bool {
        let mut sessions = lock(&self.sessions);
        let Some(kept) = sessions
            .get_mut(&live.session_id)
            .filter(|kept| kept.belongs_to(live))
        else {
            return false;
        };
        kept.pending_switch = switch;
        true
    }

    /// Invalidate the previous dialog before the hook is answered. A later change replaces
    /// this channel, so an earlier request cannot reinstate a permission.
    pub(crate) fn invalidate_memory(&self, live: &LiveClaudeSession) -> Option<ClaudeMemoryRead> {
        let mut sessions = lock(&self.sessions);
        let kept = sessions
            .get_mut(&live.session_id)
            .filter(|kept| kept.belongs_to(live))?;
        kept.auto_memory = watch::Sender::new(None);
        Some(kept.auto_memory.subscribe())
    }

    /// Whether the process still needs its new permission decision before taking a message.
    pub(crate) fn refreshing_memory(&self, live: &LiveClaudeSession) -> bool {
        lock(&self.sessions)
            .get(&live.session_id)
            .is_some_and(|kept| kept.belongs_to(live) && kept.awaiting_memory(live))
    }

    /// A queued turn may not use the old prompt or grant after a change.
    pub(crate) fn accepts_turn(&self, live: &LiveClaudeSession) -> bool {
        lock(&self.sessions)
            .get(&live.session_id)
            .is_none_or(|kept| {
                kept.belongs_to(live)
                    && !kept.awaiting_memory(live)
                    && kept.actionable_switch().is_none()
            })
    }

    /// Wait outside the reader and permission queue. A newer change closes the old watch.
    /// Return on timeout so the inspector can report Unread and a turn can decline to start.
    pub(crate) async fn wait_for_memory(&self, session_id: SessionId) {
        let wait = async {
            loop {
                let Some(mut answer) = lock(&self.sessions)
                    .get(&session_id)
                    .map(|kept| kept.auto_memory.subscribe())
                else {
                    return;
                };
                let settled = answer.wait_for(Option::is_some).await.is_ok();
                if settled && answer.has_changed().is_ok() {
                    return;
                }
            }
        };
        if let Err(error) = tokio::time::timeout(CLAUDE_REQUEST_DEADLINE, wait).await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "waiting for a memory dialog after settings changed",
                &error,
            );
        }
    }

    /// Only the process and uninterrupted payer whose dialog granted access can send it.
    pub(crate) fn memory_grant(&self, live: &LiveClaudeSession) -> Option<ClaudeControlGuard> {
        if live.spawn_bound_legs.auto_memory == Some(false) {
            return None;
        }
        let sessions = lock(&self.sessions);
        let kept = sessions
            .get(&live.session_id)
            .filter(|kept| kept.belongs_to(live))?;
        let answer = kept.auto_memory.subscribe();
        if !answer
            .borrow()
            .as_ref()
            .is_some_and(|answer| answer.grants_for(&live.spawn_bound_legs))
        {
            return None;
        }
        let admission = kept.admission.clone();
        Some(Arc::new(move || {
            admission.strong_count() > 0 && matches!(answer.has_changed(), Ok(false))
        }))
    }

    /// A policy can block a saved change even when Claude could not report the live value.
    pub(crate) fn managed_memory(&self, live: &LiveClaudeSession) -> Option<bool> {
        let sessions = lock(&self.sessions);
        let kept = sessions
            .get(&live.session_id)
            .filter(|kept| kept.belongs_to(live))?;
        let memory = kept.auto_memory.borrow();
        memory.as_ref()?.managed
    }

    /// Complete the current read even on exit. A replacement keeps its own dialog.
    pub(crate) fn keep_memory_answer(
        &self,
        live: &LiveClaudeSession,
        read: &ClaudeMemoryRead,
        memory: ClaudeMemoryAnswer,
    ) -> bool {
        let sessions = lock(&self.sessions);
        let Some(kept) = sessions.get(&live.session_id) else {
            return false;
        };
        if !kept.auto_memory.subscribe().same_channel(read)
            || !matches!(read.has_changed(), Ok(false))
        {
            return false;
        }
        if !kept.belongs_to(live) {
            kept.auto_memory
                .send_replace(Some(ClaudeMemoryAnswer::unread()));
            return false;
        }
        memory.check_prompt(live);
        kept.auto_memory.send_replace(Some(memory));
        true
    }

    /// Retry a failed read only if this process has no settings refresh in flight.
    pub(crate) async fn retry_unread_memory(
        &self,
        live: &Arc<LiveClaudeSession>,
        start: &ClaudeRunStart,
    ) {
        let read = {
            let sessions = lock(&self.sessions);
            let Some(kept) = sessions
                .get(&live.session_id)
                .filter(|kept| kept.belongs_to(live))
            else {
                return;
            };
            let answer = kept.auto_memory.borrow();
            let Some(memory) = answer.as_ref() else {
                return;
            };
            if !matches!(memory.reading, SessionAutoMemoryReading::Unread { .. }) {
                return;
            }
            kept.auto_memory.subscribe()
        };
        start.refresh_memory(live, &read, true).await;
    }

    /// Read at process start and after a protected launch's settings change.
    /// The provider request's own deadline bounds the wait.
    pub(crate) async fn list_hooks(
        &self,
        live: &LiveClaudeSession,
        sources: &ClaudeSpawnSources,
        refresh: bool,
    ) {
        let read = live
            .spawn_bound_legs
            .command_channel
            .as_ref()
            .and_then(|channel| channel.hook_read(live.channel.as_ref()));
        if refresh && read.is_none() {
            return;
        }
        let outcome = match crate::hooks::interrupt::read_catalog(live, sources).await {
            Ok(answer) => {
                let legs = &live.spawn_bound_legs;
                // An unreadable reply is not recorded, as the context read leaves one.
                match sources
                    .read_settings_sources(
                        legs.host_config_folder()
                            .expect("every Claude Code home names its config folder"),
                        &legs.working_directory,
                        legs.guest.as_deref(),
                    )
                    .await
                {
                    Err(refusal) => {
                        record_unheard_claude_failure(
                            DriverDiagnosticKind::ProcessReportFailed,
                            live.session_id,
                            "a hooks listing's repository read",
                            &refusal,
                        );
                        ClaudeKeptHookListing::Unread
                    }
                    Ok(reading) => match read_claude_hook_listing(
                        live.session_id,
                        answer.response.as_deref(),
                        &reading.sources(),
                    )
                    .await
                    {
                        Some(listing) => {
                            if let Some(read) = read
                                && let SessionHookListResponse::ByEvent { hooks, .. } =
                                    &listing.response
                            {
                                read.keep(hooks);
                            }
                            for unread in &listing.unread {
                                record_unheard_claude_failure(
                                    DriverDiagnosticKind::ProcessReportFailed,
                                    live.session_id,
                                    "a hooks listing's settings read",
                                    unread,
                                );
                            }
                            ClaudeKeptHookListing::Listed(listing.response)
                        }
                        None => ClaudeKeptHookListing::Unread,
                    },
                }
            }
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the hooks listing",
                    &error,
                );
                ClaudeKeptHookListing::Unread
            }
        };
        // A later process's entry keeps its own listing.
        if let Some(kept) = lock(&self.sessions)
            .get(&live.session_id)
            .filter(|kept| kept.process == live.process_identity)
        {
            kept.hook_listing.send_replace(Some(outcome));
        }
    }

    /// A missing list leaves the last reported names intact. An explicit empty list clears it.
    pub(crate) fn keep_context(
        &self,
        live: &LiveClaudeSession,
        files: Option<Vec<FilesystemPath>>,
        tool_names: Option<Vec<String>>,
    ) {
        if let Some(kept) = lock(&self.sessions)
            .get_mut(&live.session_id)
            .filter(|kept| kept.process == live.process_identity)
        {
            if let Some(files) = files {
                kept.files = files;
            }
            if let Some(names) = tool_names
                && kept.belongs_to(live)
            {
                kept.tool_names = names;
            }
        }
    }

    /// A stopped process drops its admission. A move also changes the watch version, so its
    /// names cannot follow the process to another payer, even after a move back.
    pub(crate) fn kept_tool_names(
        &self,
        session_id: SessionId,
        payer: &ProviderAccountId,
        process: Option<ProviderProcessIdentity>,
    ) -> Vec<String> {
        lock(&self.sessions)
            .get(&session_id)
            .filter(|kept| {
                kept.payer == *payer
                    && process.is_none_or(|expected| expected == kept.process)
                    && !kept.moved.borrow().has_changed()
            })
            .map_or_default(|kept| kept.tool_names.clone())
    }

    /// A late init frame from a retired process cannot replace the current stores.
    pub(crate) fn keep_memory_stores(&self, live: &LiveClaudeSession, stores: Vec<FilesystemPath>) {
        if let Some(kept) = lock(&self.sessions)
            .get_mut(&live.session_id)
            .filter(|kept| kept.belongs_to(live))
        {
            kept.stores = stores;
        }
    }

    /// The memory `session_id`'s last process and context read showed; `None` with no process
    /// since the daemon started. It waits only while that process's `Auto memory` answer is under
    /// way, which the control request's deadline bounds; it never asks for one.
    pub(crate) async fn kept_memory(&self, session_id: SessionId) -> Option<ClaudeKeptMemory> {
        self.wait_for_memory(session_id).await;
        let sessions = lock(&self.sessions);
        let kept = sessions.get(&session_id)?;
        let auto_memory = kept.auto_memory.borrow().as_ref().map_or_else(
            || read_claude_memory_dialog(None).0,
            |answer| answer.reading.clone(),
        );
        Some(ClaudeKeptMemory {
            files: kept.files.clone(),
            stores: kept.stores.clone(),
            auto_memory,
            applied_switch: kept.applied_switch,
            pending_switch: kept.actionable_switch(),
        })
    }

    /// The hooks `session_id`'s last process listed. It waits only while that listing is under
    /// way, which the control request's deadline bounds; it never sends a listing.
    pub(crate) async fn kept_hook_listing(&self, session_id: SessionId) -> ClaudeKeptHookListing {
        loop {
            let Some(mut listing) = lock(&self.sessions)
                .get(&session_id)
                .map(|kept| kept.hook_listing.subscribe())
            else {
                return ClaudeKeptHookListing::NoProcess;
            };
            // A closed sender means the session was forgotten or a later process took its place,
            // so the entry is looked up again.
            if let Ok(settled) = listing.wait_for(Option::is_some).await {
                return settled
                    .clone()
                    .expect("the wait answers only a settled listing");
            }
        }
    }

    /// Forgets `session_id`'s rows; called only when the session closes or is purged, never when
    /// a process ends.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.sessions).remove(&session_id);
    }
}

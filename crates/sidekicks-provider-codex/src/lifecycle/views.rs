//! What each session's task shows of its record to the driver's reads that answer at once and so
//! cannot wait their turn on the task: the service and conversation the session runs on, its
//! account, folder, the folder Codex reported, model and one live run, for its command list, a
//! request's answer, its name and its hooks, the tier it declared, its open turns, which the
//! daemon's stop interrupts, and the level Codex fell back to, which the daemon's follow reads. The
//! task updates a view after each item it handles, only where it changed, and takes it away as it
//! lets the record go. Beside the views, the instruction files and folder each session's
//! conversation was last named, kept past the record until the session's close or purge.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::agent_tools::AgentToolTarget;
use sidekicks_provider::driver::contract::params_and_results::{
    ObservedBinding, ProviderReportedLevel,
};
use sidekicks_provider::driver::mcp_server::read::{McpLegRequest, McpLiveLeg};
use sidekicks_provider::driver::mcp_server::status::McpServerStatusSink;
use sidekicks_provider::driver::native_helpers::PeerToolCheck;
use sidekicks_provider::driver::ports::BindingReports;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::driver::session_pack::SkillPack;
use sidekicks_provider::port::tool_server_route::ToolServerOwner;
use sidekicks_std::mutex_lock::lock;

use crate::commands::CodexCommandSource;
use crate::mcp::proxy::CodexProxy;
use crate::service::supervisor::CodexService;
use crate::session::state::CodexSessionRecord;
use crate::thread::view::CodexThreadPaths;
use crate::transport::connection::CodexAppServerConnection;

/// One live session's view.
struct CodexSessionView {
    agent_id: AgentId,
    connection: Weak<CodexAppServerConnection>,
    service: Arc<CodexService>,
    proxy: Option<Weak<CodexProxy>>,
    tools: tokio::sync::watch::Sender<()>,
    thread_id: String,
    provider_account_id: ProviderAccountId,
    working_directory: PathBuf,
    skill_pack: Arc<SkillPack>,
    cwd: Option<String>,
    daybreak: crate::daybreak::Daybreak,
    project_notes: Option<Arc<sidekicks_provider::account::memory_import::ProjectNotes>>,
    memory_restriction: Option<ComposedText>,
    loaded_memory: Option<bool>,
    requested_memory: Option<bool>,
    model: String,
    run_id: Option<RunId>,
    reasoning_effort: Option<RequestedEffort>,
    declared_output_speed: Option<ProviderOutputSpeedState>,
    open_turn_ids: Vec<String>,
    reported_level: Option<ProviderReportedLevel>,
}

/// The command source and tool reports of one conversation. Replacing it closes the watch.
pub(super) struct WriterView {
    /// The live command source.
    pub(super) source: CodexCommandSource,
    /// The pack already applied to this conversation.
    pub(super) skill_pack: Arc<SkillPack>,
    /// Closed when the conversation, its proxy or its payer changes.
    registration: tokio::sync::watch::Receiver<()>,
}

/// A live session's conversation as its name is drawn and told and its hooks are listed: the
/// service it is loaded on, the conversation, the account it runs on, the folder it runs in, the
/// folder Codex reported for it and the model it runs.
pub(crate) struct CodexConversationView {
    /// Closes when this caller leaves, even if a replacement opens the same thread.
    pub(crate) registration: tokio::sync::watch::Receiver<()>,
    /// The service.
    pub(crate) service: Arc<CodexService>,
    /// The conversation.
    pub(crate) thread_id: String,
    /// The account the session runs on, which a naming pass's spend is charged to.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The session's folder.
    pub(crate) working_directory: PathBuf,
    /// The folder the conversation's latest start, resume or fork reply named, `None` where it
    /// named none.
    pub(crate) cwd: Option<String>,
    /// Only the project folder granted on the currently loaded conversation.
    pub(crate) project_notes: Option<Arc<sidekicks_provider::account::memory_import::ProjectNotes>>,
    /// The managed setting that prevented this launch from enabling memory.
    pub(crate) memory_restriction: Option<ComposedText>,
    /// The effective switch the loaded conversation started with.
    pub(crate) loaded_memory: Option<bool>,
    /// The preference the session will carry through the next configuration fork.
    pub(crate) requested_memory: Option<bool>,
    /// The session's model.
    pub(crate) model: String,
}

/// Every live session's view, and every session's kept paths, for every session of one driver.
pub(crate) struct CodexSessionViews {
    binding_reports: BindingReports,
    /// Never held across an await.
    views: Mutex<HashMap<SessionId, CodexSessionView>>,
    /// The paths each session's record last held, by session; never held across an await, and
    /// never taken together with `views`.
    thread_paths: Mutex<HashMap<SessionId, CodexThreadPaths>>,
}

impl CodexSessionView {
    fn same_command_source(
        &self,
        record: &CodexSessionRecord,
        connection: &Weak<CodexAppServerConnection>,
    ) -> bool {
        self.connection.ptr_eq(connection)
            && self.same_caller(record)
            && self.daybreak == record.daybreak
            && Arc::ptr_eq(&self.skill_pack, &record.thread_settings.skill_pack)
    }

    fn command_source(&self, session_id: SessionId) -> CodexCommandSource {
        CodexCommandSource {
            session_id,
            service: Arc::clone(&self.service),
            proxy: self.proxy.clone(),
            provider_account_id: self.provider_account_id.clone(),
            working_directory: Some(self.working_directory.to_string_lossy().into_owned()),
            connection: self.connection.clone(),
            daybreak: Some(crate::daybreak::CommandThread::Live(
                self.thread_id.clone(),
                self.daybreak,
            )),
            run_id: self.run_id,
        }
    }

    fn of(record: &CodexSessionRecord, connection: Weak<CodexAppServerConnection>) -> Self {
        Self {
            connection,
            agent_id: record.lead_agent_id,
            service: Arc::clone(&record.service),
            proxy: record.mcp_proxy().map(Arc::downgrade),
            tools: Default::default(),
            thread_id: record.thread_id.clone(),
            provider_account_id: record.provider_account_id.clone(),
            working_directory: record.thread_settings.working_directory.clone(),
            skill_pack: Arc::clone(&record.thread_settings.skill_pack),
            cwd: record.thread_paths.cwd.clone(),
            daybreak: record.daybreak,
            project_notes: record.thread_settings.project_notes().cloned(),
            memory_restriction: record.thread_settings.memory_restriction.clone(),
            loaded_memory: record.thread_settings.effective_auto_memory(),
            requested_memory: record.thread_settings.auto_memory,
            model: record.thread_settings.model.clone(),
            run_id: record.sole_active_run(),
            reasoning_effort: record.thread_settings.applied_effort.clone(),
            declared_output_speed: record.declared_output_speed.clone(),
            open_turn_ids: record
                .active_turns
                .iter()
                .map(|(turn_id, _)| turn_id.clone())
                .collect(),
            reported_level: compose_reported_level(record),
        }
    }

    fn same_caller(&self, record: &CodexSessionRecord) -> bool {
        let same_proxy = match (&self.proxy, record.mcp_proxy()) {
            (None, None) => true,
            (Some(old), Some(current)) => old.as_ptr() == Arc::as_ptr(current),
            _ => false,
        };
        same_proxy
            && self.agent_id == record.lead_agent_id
            && Arc::ptr_eq(&self.service, &record.service)
            && self.thread_id == record.thread_id
            && self.provider_account_id == record.provider_account_id
            && self.working_directory == record.thread_settings.working_directory
    }

    fn shows(
        &self,
        record: &CodexSessionRecord,
        connection: &Weak<CodexAppServerConnection>,
    ) -> bool {
        self.same_command_source(record, connection)
            && self.cwd == record.thread_paths.cwd
            && self.model == record.thread_settings.model
            && self.requested_memory == record.thread_settings.auto_memory
            && (record.is_config_fork_owed
                || (self.loaded_memory == record.thread_settings.effective_auto_memory()
                    && match (&self.project_notes, record.thread_settings.project_notes()) {
                        (Some(shown), Some(granted)) => Arc::ptr_eq(shown, granted),
                        (None, None) => true,
                        _ => false,
                    }
                    && self.memory_restriction == record.thread_settings.memory_restriction))
            && self.run_id == record.sole_active_run()
            && self.reasoning_effort == record.thread_settings.applied_effort
            && self.declared_output_speed == record.declared_output_speed
            && self
                .open_turn_ids
                .iter()
                .eq(record.active_turns.iter().map(|(turn_id, _)| turn_id))
            && self.reported_level == compose_reported_level(record)
    }
}

impl CodexSessionViews {
    /// Creates the views that report changes to a session's applied binding.
    pub(crate) fn new(binding_reports: BindingReports) -> Self {
        Self {
            binding_reports,
            views: Mutex::default(),
            thread_paths: Mutex::default(),
        }
    }

    /// Publish the latest view and report when its command source needs a new list.
    pub(crate) fn show(&self, record: &CodexSessionRecord) -> bool {
        self.keep_thread_paths(record);
        let connection = record
            .service
            .connection()
            .map(|dial| Arc::downgrade(&dial))
            .unwrap_or_default();
        let mut views = self.lock();
        if views
            .get(&record.session_id)
            .is_some_and(|view| view.shows(record, &connection))
        {
            return false;
        }
        let refresh_commands = views
            .get(&record.session_id)
            .is_none_or(|view| !view.same_command_source(record, &connection));
        let mut next = CodexSessionView::of(record, connection);
        if record.is_config_fork_owed
            && let Some(view) = views.get(&record.session_id)
            && view.thread_id == record.thread_id
            && Arc::ptr_eq(&view.service, &record.service)
        {
            next.loaded_memory = view.loaded_memory;
            next.project_notes.clone_from(&view.project_notes);
            next.memory_restriction.clone_from(&view.memory_restriction);
        }
        // Model, speed and open-turn reports on the same listener do not
        // replace its authority. Dropping the original view closes its watch.
        if let Some(previous) = views.get(&record.session_id)
            && previous.same_caller(record)
        {
            next.tools = previous.tools.clone();
        }
        let previous = views.insert(record.session_id, next);
        drop(views);
        if let Some(view) = &previous {
            if !Arc::ptr_eq(&view.service, &record.service) {
                view.service.wake_limit_watch(false);
            } else if view.model != record.thread_settings.model
                || (!view.open_turn_ids.is_empty() && record.active_turns.is_empty())
            {
                record.service.wake_limit_watch(false);
            }
        }
        if previous.is_none_or(|view| {
            view.model != record.thread_settings.model
                || view.daybreak != record.daybreak
                || view.reasoning_effort != record.thread_settings.applied_effort
                || view.declared_output_speed != record.declared_output_speed
        }) && let Some(reports) = self.binding_reports.port()
        {
            reports.binding_changed(record.session_id);
        }
        refresh_commands
    }

    /// Takes `session_id`'s view away as its record is let go; its kept paths stay.
    pub(crate) fn remove(&self, session_id: SessionId) {
        let removed = self.lock().remove(&session_id);
        if let Some(view) = removed {
            view.service.wake_limit_watch(false);
            if let Some(reports) = self.binding_reports.port() {
                reports.binding_changed(session_id);
            }
        }
    }

    /// The instruction files and folder `session_id`'s conversation was last named, kept past its
    /// record; `None` before any record of it was shown, and after its close or purge.
    pub(crate) fn thread_paths(&self, session_id: SessionId) -> Option<CodexThreadPaths> {
        lock(&self.thread_paths).get(&session_id).cloned()
    }

    /// Drops `session_id`'s kept paths at its close or purge.
    pub(crate) fn forget_thread_paths(&self, session_id: SessionId) {
        lock(&self.thread_paths).remove(&session_id);
    }

    /// What `session_id`'s command list is read from, `None` with no live record.
    pub(crate) fn command_source(&self, session_id: SessionId) -> Option<CodexCommandSource> {
        Some(self.lock().get(&session_id)?.command_source(session_id))
    }

    /// Match a planning session's live command source and tool identities in one read.
    pub(super) fn writer(&self, session_id: SessionId) -> Option<WriterView> {
        let views = self.lock();
        let view = views.get(&session_id)?;
        Some(WriterView {
            source: view.command_source(session_id),
            skill_pack: Arc::clone(&view.skill_pack),
            registration: view.tools.subscribe(),
        })
    }

    /// A pack change invalidates a listing even on an unchanged tool registration.
    pub(super) fn still_writing(&self, writer: &WriterView) -> bool {
        self.lock()
            .get(&writer.source.session_id)
            .is_some_and(|view| {
                writer.registration.same_channel(&view.tools.subscribe())
                    && Arc::ptr_eq(&writer.skill_pack, &view.skill_pack)
            })
    }

    /// Resolve the producing registration without assuming its id belongs to a run.
    pub(crate) fn server_leg(&self, leg: &McpLegRequest) -> Option<McpLiveLeg> {
        let views = self.lock();
        let view = views.get(&leg.session)?;
        let proxy = view.proxy.as_ref()?.upgrade()?;
        if proxy.binding_id().as_ref() != Some(&leg.registration)
            || !view.service.serves_account(&view.provider_account_id)
        {
            return None;
        }
        Some(McpLiveLeg {
            generation: proxy.generation(),
            project: proxy.project_root(),
            account: view.provider_account_id.clone(),
            folder: sidekicks_contracts::place::PlacedPath {
                path: sidekicks_contracts::free_form_string::FilesystemPath::new(
                    view.working_directory.to_str()?.to_owned(),
                )
                .ok()?,
                place: view
                    .service
                    .dependencies()
                    .guest
                    .as_ref()
                    .map(|guest| guest.place.clone()),
            },
            enabled: proxy.admits(&leg.binding),
        })
    }

    /// The service `session_id`'s conversation is loaded on, `None` with no live record.
    pub(crate) fn service(&self, session_id: SessionId) -> Option<Arc<CodexService>> {
        self.lock()
            .get(&session_id)
            .map(|view| Arc::clone(&view.service))
    }

    /// `session_id`'s conversation, `None` with no live record.
    pub(crate) fn conversation(&self, session_id: SessionId) -> Option<CodexConversationView> {
        self.lock()
            .get(&session_id)
            .map(|view| CodexConversationView {
                registration: view.tools.subscribe(),
                service: Arc::clone(&view.service),
                thread_id: view.thread_id.clone(),
                provider_account_id: view.provider_account_id.clone(),
                working_directory: view.working_directory.clone(),
                cwd: view.cwd.clone(),
                project_notes: view.project_notes.clone(),
                memory_restriction: view.memory_restriction.clone(),
                loaded_memory: view.loaded_memory,
                requested_memory: view.requested_memory,
                model: view.model.clone(),
            })
    }

    /// Retain only the addressed conversation's original table and payer.
    pub(crate) fn peer_tool_check(
        &self,
        session: SessionId,
        agent: AgentId,
    ) -> Option<PeerToolCheck> {
        let views = self.lock();
        let view = views.get(&session).filter(|view| view.agent_id == agent)?;
        let proxy = view.proxy.clone()?;
        let registration = view.tools.subscribe();
        Some(Arc::new(move |target| {
            matches!(registration.has_changed(), Ok(false))
                && proxy.upgrade().is_some_and(|proxy| match target {
                    AgentToolTarget::Server(binding) => proxy.current_registration(binding),
                    AgentToolTarget::Callback(name) => {
                        proxy.is_live() && proxy.callback_names.contains(name)
                    }
                    AgentToolTarget::Page => false,
                })
        }))
    }

    /// Check the accepted conversation and grant, including same-agent replacements.
    pub(crate) fn watch_tools(
        &self,
        session_id: SessionId,
        owner: &ToolServerOwner,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        let views = self.lock();
        let view = views.get(&session_id)?;
        let proxy = view.proxy.as_ref()?.upgrade()?;
        (view.agent_id == owner.agent_id && proxy.generation() == owner.generation)
            .then(|| view.tools.subscribe())
    }

    /// Every live turn of `session_id`'s conversation, oldest first; none with no live record.
    pub(crate) fn open_turn_ids(&self, session_id: SessionId) -> Vec<String> {
        self.lock()
            .get(&session_id)
            .map_or_default(|view| view.open_turn_ids.clone())
    }

    /// The level and speed the live conversation last declared.
    pub(crate) fn observed_binding(&self, session_id: SessionId, model: &str) -> ObservedBinding {
        self.lock()
            .get(&session_id)
            .map_or_default(|view| ObservedBinding {
                effort: match &view.reasoning_effort {
                    Some(RequestedEffort::Level(level)) if view.model == model => {
                        Some(level.clone())
                    }
                    _ => None,
                },
                output_speed: view.declared_output_speed.clone(),
                options: view.daybreak.observed(),
            })
    }

    /// The level Codex fell back to for `session_id`'s conversation, in the session's mode, until
    /// the daemon stores it or the level moves; `None` with no live record or no fallback.
    pub(crate) fn reported_level(&self, session_id: SessionId) -> Option<ProviderReportedLevel> {
        self.lock()
            .get(&session_id)
            .and_then(|view| view.reported_level)
    }

    // Copies the record's paths, only where they changed.
    fn keep_thread_paths(&self, record: &CodexSessionRecord) {
        let mut kept = lock(&self.thread_paths);
        if kept.get(&record.session_id) != Some(&record.thread_paths) {
            kept.insert(record.session_id, record.thread_paths.clone());
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, CodexSessionView>> {
        lock(&self.views)
    }
}

// The level `record`'s conversation fell back to, reported in the mode the session runs.
fn compose_reported_level(record: &CodexSessionRecord) -> Option<ProviderReportedLevel> {
    let process = record.service.process_identity()?;
    record.fallback_level.map(|level| ProviderReportedLevel {
        process,
        level: Some(level),
        session_mode: record.session_mode,
    })
}

#[cfg(test)]
mod tests {
    use sidekicks_provider::driver::ports::DriverPorts;

    use super::CodexSessionViews;
    use crate::session::test_fixture::TestCodexSession;
    use crate::thread::view::CodexThreadPaths;

    // Kills keeping the paths on the record alone, or dropping them with the view: a session whose
    // record was let go or disposed would read as never loaded until its close.
    #[tokio::test(start_paused = true)]
    async fn a_let_go_records_paths_are_still_answered() {
        let mut session = TestCodexSession::start().await;
        let paths = CodexThreadPaths {
            instruction_sources: vec!["/work/repository/AGENTS.md".to_owned()],
            cwd: Some("/work/repository".to_owned()),
        };
        session.task.record.thread_paths = paths.clone();
        let session_id = session.task.record.session_id;
        let views = CodexSessionViews::new(DriverPorts::new().binding_reports);
        views.show(&session.task.record);

        views.remove(session_id);
        drop(session);

        assert_eq!(views.thread_paths(session_id), Some(paths));
    }
}

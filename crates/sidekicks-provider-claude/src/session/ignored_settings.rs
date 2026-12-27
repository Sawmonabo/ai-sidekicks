//! The settings a Claude Code process runs without, raised as the session's `settingsIgnored`
//! notices in Claude Code's own words: each file or key its `get_settings` reply says it dropped,
//! asked as the process starts and again after each settings file's change; a managed
//! `cleanupPeriodDays` below app retention and each malformed entry `claude doctor` skipped
//! while the rest of its file loaded, which no reply names. A notice on the account folder's copy
//! of the person's settings names the person's own file. Each notice names the lead whose process
//! reported it. Each start's first reading posts every notice it finds; a reading of an earlier
//! start's process, or of a start that failed, posts nothing once a later start began. Within a
//! start a notice is posted once while its readings keep finding it; one a later reading no longer
//! carries is let go, so its return posts it again. A settings change is read again after a quiet
//! second.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::events::{
    SessionNoticePostedPayload, SettingsIgnoredAtKeyNotice, SettingsIgnoredKind,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::delivery::claude_delivery_origin;
use crate::run::start::ClaudeRunStart;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::spawn_sources::{
    ClaudeSettingsSourcesReading, ClaudeSpawnSources,
};
use crate::session::ignored_settings::doctor::{
    ClaudeDoctorReadings, hash_claude_settings_content,
};
use crate::session::memory::CLAUDE_AUTO_MEMORY_SETTING;
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::person_files::{ClaudePersonFiles, provider_path};
use crate::session::settings_file::{find_claude_setting, read_claude_managed_setting};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeSettingsReply, FLAG_SETTINGS_SOURCE, POLICY_SETTINGS_SOURCE,
};
use crate::spawn::own_setup::ClaudeOwnSetup;
use crate::spawn::settings::private_file::compose_claude_private_files_folder;
use crate::spawn::settings::{CLAUDE_CLEANUP_PERIOD_DAYS, CLAUDE_CLEANUP_PERIOD_SETTING};

mod doctor;

// How long the settings files stay unchanged before a change is read, so a save that truncates
// and then writes is read once, whole.
const SETTINGS_QUIET_TIME: Duration = Duration::from_secs(1);

/// One settings file, or one key in it, that Claude Code dropped, in its own words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeDroppedSetting {
    /// The file, as Claude Code names it.
    pub(crate) file: String,
    /// The key with the bad value, dotted; empty where the whole file was dropped.
    pub(crate) key: String,
    /// Claude Code's words for what is wrong.
    pub(crate) message: String,
}

/// What a `get_settings` reply says of the settings a process runs without: each file or key it
/// dropped, the source whose `cleanupPeriodDays` is in force, with that value, and the effective
/// `autoMemoryEnabled` with the source that sets it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ClaudeSettingsReport {
    /// Each file or key Claude Code dropped.
    pub(crate) dropped: Vec<ClaudeDroppedSetting>,
    /// The source that sets the retention in force and its value; `None` where none sets it.
    pub(crate) retention: Option<(String, f64)>,
    /// The managed memory setting, when the effective settings and its source agree.
    pub(crate) managed_memory: Option<bool>,
}

/// Every session's followed process and the settings notices its starts raised, posted through
/// the run engine's dispatch, and the `claude doctor` runs they share.
pub(crate) struct ClaudeIgnoredSettings {
    doctor: ClaudeDoctorReadings,
    dispatch: Arc<dyn InboundDispatch>,
    daemon_private_files_folder: PathBuf,
    starts: AtomicU64,
    sessions: Mutex<HashMap<SessionId, ClaudeSessionSettings>>,
}

/// One session's followed process, while one runs, and the notices its starts raised.
#[derive(Default)]
struct ClaudeSessionSettings {
    watch: Option<Arc<ClaudeSettingsWatch>>,
    // Held across a whole reading, so two readings never post out of order.
    notices: Arc<tokio::sync::Mutex<ClaudeRaisedSettingsNotices>>,
}

/// One process whose settings are read: the lead it runs, where it reads them from, the build it
/// runs, its start and the session's notices.
pub(crate) struct ClaudeSettingsWatch {
    session_id: SessionId,
    agent_id: AgentId,
    channel: Arc<dyn ClaudeProcessChannel>,
    sources: ClaudeSettingsSourcesReading,
    executable: Arc<ResolvedProviderExecutable>,
    // Set as the process is followed; never 0.
    start: u64,
    notices: Arc<tokio::sync::Mutex<ClaudeRaisedSettingsNotices>>,
}

/// Which reading raised a notice.
#[derive(Clone, Copy)]
enum ClaudeSettingsReader {
    /// The process's `get_settings` reply.
    Reply,
    /// `claude doctor`.
    Doctor,
}

/// A notice the readings still find, by the file and the key it names.
type ClaudeNoticePlace = (Option<FilesystemPath>, Option<ComposedText>);

/// The notices the current start's readings still find, by the reading that last carried each;
/// the start whose readings post, 0 for none; whether that start's first reading began; and the
/// settings content the newest doctor reading is of.
#[derive(Default)]
struct ClaudeRaisedSettingsNotices {
    by_reply: Vec<SettingsIgnoredAtKeyNotice>,
    by_doctor: Vec<SettingsIgnoredAtKeyNotice>,
    start: u64,
    has_reading_begun: bool,
    doctor_content: Option<blake3::Hash>,
}

/// Reads what `reply` says the process runs without; a row naming no file or no words is passed
/// over, since it names nothing to show.
pub(crate) fn read_claude_settings_report(reply: &ClaudeSettingsReply) -> ClaudeSettingsReport {
    let dropped = reply
        .errors
        .iter()
        .flat_map(|errors| &errors.0)
        .filter_map(|row| {
            Some(ClaudeDroppedSetting {
                file: row.file.clone()?,
                key: row.path.clone().unwrap_or_default(),
                message: row.message.clone()?,
            })
        })
        .collect();
    ClaudeSettingsReport {
        dropped,
        retention: find_deciding_source(reply, &[CLAUDE_CLEANUP_PERIOD_SETTING])
            .and_then(|(source, days)| Some((source.to_owned(), days.as_f64()?))),
        managed_memory: read_claude_managed_memory(reply),
    }
}

/// The managed value only when the same response says it took effect.
pub(crate) fn read_claude_managed_memory(reply: &ClaudeSettingsReply) -> Option<bool> {
    let (POLICY_SETTINGS_SOURCE, value) =
        effective_setting_source(reply, &[CLAUDE_AUTO_MEMORY_SETTING])?
    else {
        return None;
    };
    value.as_bool()
}

/// The same managed restriction applies on a press and before the next turn.
pub(super) fn blocking_memory_policy(managed: Option<bool>, requested: bool) -> Option<bool> {
    managed.filter(|setting| *setting != requested)
}

/// Attribute a scalar only when the last source setting that exact key agrees with the merge.
/// An unrelated key in the same object cannot establish the source.
pub(crate) fn effective_setting_source<'a>(
    reply: &'a ClaudeSettingsReply,
    path: &[&str],
) -> Option<(&'a str, &'a Value)> {
    let effective = find_claude_setting(reply.effective.as_ref()?.as_object()?, path)?;
    let (source, value) = find_deciding_source(reply, path)?;
    (effective == value).then_some((source, effective))
}

// Claude Code lists sources lowest first. Never skip an unreadable higher source and
// credit a lower one, even if the two values might be identical.
fn find_deciding_source<'a>(
    reply: &'a ClaudeSettingsReply,
    path: &[&str],
) -> Option<(&'a str, &'a Value)> {
    for row in reply.sources.as_ref()?.as_array()?.iter().rev() {
        let settings = row.get("settings")?.as_object()?;
        if let Some(value) = find_claude_setting(settings, path) {
            return Some((row.get("source")?.as_str()?, value));
        }
    }
    None
}

impl ClaudeSettingsWatch {
    /// A watch of the process on `channel`, which runs the lead `agent_id`, reading its settings
    /// from `sources`.
    pub(crate) fn new(
        session_id: SessionId,
        agent_id: AgentId,
        channel: Arc<dyn ClaudeProcessChannel>,
        sources: ClaudeSettingsSourcesReading,
        executable: ResolvedProviderExecutable,
    ) -> Self {
        Self {
            session_id,
            agent_id,
            channel,
            sources,
            executable: Arc::new(executable),
            start: 0,
            notices: Arc::default(),
        }
    }
}

impl ClaudeIgnoredSettings {
    /// No watch yet; each notice is posted through `dispatch`, each `claude doctor` run starts on
    /// `spawner`, and the daemon's own settings files under `data_folder` are never reported.
    pub(crate) fn new(
        spawner: Spawner,
        own_setup: Arc<ClaudeOwnSetup>,
        dispatch: Arc<dyn InboundDispatch>,
        data_folder: &Path,
    ) -> Self {
        Self {
            doctor: ClaudeDoctorReadings::new(spawner, own_setup),
            dispatch,
            daemon_private_files_folder: compose_claude_private_files_folder(data_folder),
            starts: AtomicU64::new(0),
            sessions: Mutex::default(),
        }
    }

    /// Follows `watch`'s process in place of the session's earlier one: its start's readings alone
    /// post from now on, raising what its start's `report` names, then, in the background, what
    /// `claude doctor` reports of its settings.
    pub(crate) fn follow(
        self: &Arc<Self>,
        mut watch: ClaudeSettingsWatch,
        report: ClaudeSettingsReport,
    ) {
        watch.start = self.starts.fetch_add(1, Ordering::Relaxed) + 1;
        let watch = {
            let mut sessions = lock(&self.sessions);
            let session = sessions.entry(watch.session_id).or_default();
            watch.notices = Arc::clone(&session.notices);
            let watch = Arc::new(watch);
            session.watch = Some(Arc::clone(&watch));
            watch
        };
        let ignored = Arc::clone(self);
        tokio::spawn(async move {
            watch.notices.lock().await.begin_start(watch.start);
            ignored.raise_from_reply(&watch, &report).await;
            ignored.raise_from_doctor(&watch).await;
        });
    }

    /// Lets no earlier start's reading post once a start of the session failed before its
    /// process was followed, in the background; a session whose earlier process still runs, as
    /// under a fork that failed, keeps its readings.
    pub(crate) fn end_failed_start(&self, session_id: SessionId) {
        let notices = {
            let mut sessions = lock(&self.sessions);
            let session = sessions.entry(session_id).or_default();
            if session.watch.is_some() {
                return;
            }
            Arc::clone(&session.notices)
        };
        tokio::spawn(async move {
            notices.lock().await.begin_start(0);
        });
    }

    fn watch_for(&self, live: &LiveClaudeSession) -> Option<Arc<ClaudeSettingsWatch>> {
        lock(&self.sessions)
            .get(&live.session_id)
            .and_then(|session| session.watch.clone())
            .filter(|watch| Arc::ptr_eq(&watch.channel, &live.channel))
    }

    /// Invalidate grants before answering the hook. After the reply, refresh
    /// the grants and read the notices again after a quiet second.
    pub(crate) async fn read_again(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        start: &ClaudeRunStart,
        sources: &Arc<ClaudeSpawnSources>,
        answer: impl Future<Output = bool> + Send,
    ) {
        live.invalidate_mcp_settings();
        let session_id = live.session_id;
        let watch = self.watch_for(live);
        let read = watch
            .as_ref()
            .and_then(|_| live.inspector_reads.invalidate_memory(live));
        let resources = live.invalidate_resource_programs();
        let programs = live.suspend_programs();
        let refresh_hooks = programs.is_some();
        // The guest owns publication. Don't acknowledge the change until
        // the old revision can no longer receive an outstanding verdict.
        let programs = match programs {
            Some(change) if change.suspend_guest().await.is_err() => {
                live.launch_held.require_relaunch_before_next_turn();
                if let Err(error) = change.retire().await {
                    tracing::warn!(
                        kind = ?error.kind(), "could not confirm protected server retirement"
                    );
                    // A missing guest endpoint can precede its owner's shutdown.
                    // Only stop the original, still-live process. Never acknowledge
                    // an unconfirmed revocation, including during replacement.
                    if start.is_live(live) && live.process_exit.get().is_none() {
                        live.channel.terminate().await;
                        start.restarts.start_owed_relaunch(live);
                    }
                    return;
                }
                None
            }
            current => Some((resources, current)),
        };
        answer.await;
        if programs.is_none() {
            start.restarts.start_owed_relaunch(live);
        }
        // Release the reader so it can process the replies to the following controls.
        let sources = Arc::clone(sources);
        let ignored = Arc::clone(self);
        let live = Arc::clone(live);
        let start = start.clone();
        tokio::spawn(async move {
            let turn = hold_claude_permission_sends(session_id).await;
            start.follow_settings_change(&live, &turn, programs).await;
            drop(turn);
            if refresh_hooks && start.is_live(&live) {
                let hooks = Arc::clone(&live);
                tokio::spawn(async move {
                    hooks
                        .inspector_reads
                        .list_hooks(&hooks, &sources, true)
                        .await;
                });
            }
            let mcp = Arc::clone(&live);
            tokio::spawn(async move { mcp.refresh_mcp_settings().await });
            let (Some(read), Some(watch)) = (read, watch) else {
                return;
            };
            tokio::time::sleep(SETTINGS_QUIET_TIME).await;
            if read.has_changed().is_err() {
                return;
            }
            if let Some(report) = start.refresh_memory(&live, &read, true).await {
                ignored.raise_from_reply(&watch, &report).await;
            }
            ignored.raise_from_doctor(&watch).await;
        });
    }

    /// Explain a managed setting only on a press, for the process that supplied the policy.
    pub(crate) async fn memory_restriction(
        &self,
        live: &LiveClaudeSession,
        enabled: bool,
    ) -> Option<ComposedText> {
        let watch = self.watch_for(live);
        let managed = live.inspector_reads.managed_memory(live);
        let reason = memory_restriction(
            live.session_id,
            enabled,
            managed,
            watch
                .as_ref()
                .and_then(|watch| watch.sources.sources().managed_settings_folder),
        )
        .await?;
        (managed == live.inspector_reads.managed_memory(live)).then_some(reason)
    }

    /// Stops following the session's process once it ended.
    pub(crate) fn forget_process(&self, session_id: SessionId) {
        if let Some(session) = lock(&self.sessions).get_mut(&session_id) {
            session.watch = None;
        }
    }

    /// Forgets the session once it closed, with the doctor reading of its settings files where no
    /// other session reads them.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        // Under the sessions' lock, so a reading in flight for it never asks the doctor after.
        let mut sessions = lock(&self.sessions);
        sessions.remove(&session_id);
        self.doctor.forget_session(session_id);
    }

    // Posts each notice `report` raises that the start's readings did not already find, unless a
    // later start began.
    async fn raise_from_reply(&self, watch: &ClaudeSettingsWatch, report: &ClaudeSettingsReport) {
        let mut raised = watch.notices.lock().await;
        if raised.start != watch.start {
            return;
        }
        let sources = watch.sources.sources();
        let mut notices = self.dropped_setting_notices(
            watch.session_id,
            watch.agent_id,
            &report.dropped,
            sources.person_files(),
            watch.executable.guest.as_deref(),
        );
        let managed_settings_folder = sources.managed_settings_folder;
        if let Some(notice) = retention_notice(
            watch.session_id,
            watch.agent_id,
            report,
            managed_settings_folder,
        )
        .await
        {
            notices.push(notice);
        }
        let posts = raised.take_fresh(ClaudeSettingsReader::Reply, notices);
        self.post_notices(watch.session_id, posts).await;
    }

    // Posts each entry `claude doctor` reports of the watch's settings content that the start's
    // readings did not already find, unless the content changed while it ran, a newer content of
    // the same files replaced its run, or a later start began.
    async fn raise_from_doctor(&self, watch: &ClaudeSettingsWatch) {
        let sources = watch.sources.sources();
        let settings =
            hash_claude_settings_content(&sources, &watch.executable.resolved_executable_path)
                .await;
        {
            let mut raised = watch.notices.lock().await;
            if raised.start != watch.start {
                return;
            }
            raised.doctor_content = Some(settings.content);
        }
        // Asked under the sessions' lock, so a session closed meanwhile adds no reading.
        let reading = {
            let sessions = lock(&self.sessions);
            if !sessions.contains_key(&watch.session_id) {
                return;
            }
            self.doctor.read(
                watch.session_id,
                settings,
                &watch.executable,
                sources.person_files().account_home(),
                &provider_path(sources.project_folder.working_folder),
            )
        };
        let Some(entries) = reading.await else {
            return;
        };
        let mut raised = watch.notices.lock().await;
        if raised.start != watch.start || raised.doctor_content != Some(settings.content) {
            return;
        }
        let notices = self.dropped_setting_notices(
            watch.session_id,
            watch.agent_id,
            &entries,
            sources.person_files(),
            watch.executable.guest.as_deref(),
        );
        let posts = raised.take_fresh(ClaudeSettingsReader::Doctor, notices);
        self.post_notices(watch.session_id, posts).await;
    }

    // Posts each notice on the session; the process may be gone, so none goes through its queue.
    async fn post_notices(&self, session_id: SessionId, notices: Vec<SessionNoticePostedPayload>) {
        for notice in notices {
            drop(
                dispatch_delivery(
                    &*self.dispatch,
                    claude_delivery_origin(None, None),
                    InboundDelivery::SessionNotice { session_id, notice },
                )
                .await,
            );
        }
    }

    // The notice of each dropped setting of the lead `agent_id`'s process: its file, the person's
    // own for the copy `person_files` stands in for, its key where one was named, and Claude Code's
    // words. A file of the daemon's own, or one named by no absolute path (the inline settings a
    // one-shot command takes), is never reported.
    fn dropped_setting_notices(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        dropped: &[ClaudeDroppedSetting],
        person_files: ClaudePersonFiles<'_>,
        guest: Option<&sidekicks_provider::wsl::GuestHome>,
    ) -> Vec<SettingsIgnoredAtKeyNotice> {
        let private = guest.map(|guest| compose_claude_private_files_folder(&guest.data));
        dropped
            .iter()
            .filter(|dropped| {
                let file = Path::new(&dropped.file);
                if let Some(private) = &private {
                    sidekicks_platforms::PathRules::Posix.is_absolute(&dropped.file)
                        && !file.starts_with(private)
                } else {
                    file.is_absolute() && !file.starts_with(&self.daemon_private_files_folder)
                }
            })
            .map(|dropped| SettingsIgnoredAtKeyNotice {
                session_id,
                kind: SettingsIgnoredKind::Value,
                provider: DESCRIPTOR.provider_id(),
                agent_id,
                file: FilesystemPath::new(person_files.name_as_person(&dropped.file)).ok(),
                key: ComposedText::new(dropped.key.clone()),
                line: None,
                text: read_provider_words(&dropped.message),
            })
            .collect()
    }
}

// The notice of the lead `agent_id`'s process for a retention in force below the daemon's, set by a
// source other than the daemon's own, naming the managed file in `managed_settings_folder` that
// sets it where that source is the managed one and the daemon can read every managed file; a
// managed folder that cannot be read is recorded, and the notice then names no file.
async fn retention_notice(
    session_id: SessionId,
    agent_id: AgentId,
    report: &ClaudeSettingsReport,
    managed_settings_folder: Option<&Path>,
) -> Option<SettingsIgnoredAtKeyNotice> {
    let retention = f64::from(CLAUDE_CLEANUP_PERIOD_DAYS);
    let (source, _) = report
        .retention
        .as_ref()
        .filter(|(source, days)| source != FLAG_SETTINGS_SOURCE && *days < retention)?;
    let mut file = None;
    if source == POLICY_SETTINGS_SOURCE
        && let Some(folder) = managed_settings_folder
    {
        file = find_deciding_managed_file(
            session_id,
            folder,
            CLAUDE_CLEANUP_PERIOD_SETTING,
            Value::as_f64,
            |days| *days < retention,
        )
        .await;
    }
    Some(SettingsIgnoredAtKeyNotice {
        session_id,
        kind: SettingsIgnoredKind::Value,
        provider: DESCRIPTOR.provider_id(),
        agent_id,
        file,
        key: ComposedText::new(CLAUDE_CLEANUP_PERIOD_SETTING.to_owned()),
        line: None,
        text: None,
    })
}

// Include the file only when every managed layer could be read and agrees with the policy.
async fn memory_restriction(
    session_id: SessionId,
    enabled: bool,
    managed: Option<bool>,
    managed_settings_folder: Option<&Path>,
) -> Option<ComposedText> {
    let effective = blocking_memory_policy(managed, enabled)?;
    let file = if let Some(folder) = managed_settings_folder {
        find_deciding_managed_file(
            session_id,
            folder,
            CLAUDE_AUTO_MEMORY_SETTING,
            Value::as_bool,
            |value| *value == effective,
        )
        .await
    } else {
        None
    };
    let state = if effective { "on" } else { "off" };
    let mut reason = format!("Choice saved · Managed settings set Auto memory to {state}");
    if let Some(file) = file {
        reason.push_str(" · ");
        reason.push_str(file.as_str());
    }
    ComposedText::new(reason)
}

// The managed file in `managed_settings_folder` whose value of `key` is in force, where
// `is_in_force` takes that value and every managed file could be read, since an unread file could
// have set the value instead; each failure is recorded, and a path the wire cannot carry is named
// as no file.
async fn find_deciding_managed_file<Setting>(
    session_id: SessionId,
    managed_settings_folder: &Path,
    key: &str,
    select: impl Fn(&Value) -> Option<Setting>,
    is_in_force: impl Fn(&Setting) -> bool,
) -> Option<FilesystemPath> {
    let read = read_claude_managed_setting(managed_settings_folder, &[key], select).await;
    for failure in &read.failures {
        record_unheard_claude_failure(
            DriverDiagnosticKind::ProcessReportFailed,
            session_id,
            "a managed settings read",
            failure,
        );
    }
    read.deciding
        .filter(|setting| read.failures.is_empty() && is_in_force(&setting.value))
        .and_then(|setting| {
            FilesystemPath::new(provider_path(&setting.file).to_string_lossy().into_owned()).ok()
        })
}

fn place_of(notice: &SettingsIgnoredAtKeyNotice) -> ClaudeNoticePlace {
    (notice.file.clone(), notice.key.clone())
}

impl ClaudeRaisedSettingsNotices {
    // Lets only `start`'s readings post from now on, its first beginning a new reading.
    fn begin_start(&mut self, start: u64) {
        self.start = start;
        self.has_reading_begun = false;
    }

    // What `reader`'s new `notices` post, in order: each notice the start's readings did not find
    // before, each place once. A start's first reading finds none before it, so it posts every
    // notice it finds.
    fn take_fresh(
        &mut self,
        reader: ClaudeSettingsReader,
        notices: Vec<SettingsIgnoredAtKeyNotice>,
    ) -> Vec<SessionNoticePostedPayload> {
        if !self.has_reading_begun {
            self.has_reading_begun = true;
            self.by_reply.clear();
            self.by_doctor.clear();
        }
        let before: Vec<ClaudeNoticePlace> = self.standing().iter().map(place_of).collect();
        let mut kept: Vec<SettingsIgnoredAtKeyNotice> = Vec::new();
        for notice in notices {
            if !kept.iter().any(|held| place_of(held) == place_of(&notice)) {
                kept.push(notice);
            }
        }
        match reader {
            ClaudeSettingsReader::Reply => self.by_reply = kept,
            ClaudeSettingsReader::Doctor => self.by_doctor = kept,
        }
        self.standing()
            .into_iter()
            .filter(|notice| !before.contains(&place_of(notice)))
            .map(SessionNoticePostedPayload::SettingsIgnoredAtKey)
            .collect()
    }

    // Every notice the start's readings still find, each place once, the reply's first.
    fn standing(&self) -> Vec<SettingsIgnoredAtKeyNotice> {
        let mut standing: Vec<SettingsIgnoredAtKeyNotice> = Vec::new();
        for notice in self.by_reply.iter().chain(&self.by_doctor) {
            if !standing
                .iter()
                .any(|held| place_of(held) == place_of(notice))
            {
                standing.push(notice.clone());
            }
        }
        standing
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sidekicks_provider::driver::test_registry::new_session_id;

    use super::{POLICY_SETTINGS_SOURCE, memory_restriction, read_claude_settings_report};
    use crate::session::memory::CLAUDE_AUTO_MEMORY_SETTING;
    use crate::session::transport::control::ClaudeSettingsReply;

    // A press names the managed file only when it overrides the requested value.
    #[tokio::test]
    async fn an_outranked_auto_memory_switch_names_the_managed_file() {
        let managed = tempfile::tempdir().expect("a managed settings folder");
        let managed_file = managed.path().join("managed-settings.json");
        let settings = json!({CLAUDE_AUTO_MEMORY_SETTING: false});
        std::fs::write(&managed_file, settings.to_string()).expect("the managed file is written");
        let session_id = new_session_id();
        let managed_value = |source: &str| {
            let report = read_claude_settings_report(&ClaudeSettingsReply {
                effective: Some(settings.clone()),
                sources: Some(json!([{"source": source, "settings": settings}])),
                ..ClaudeSettingsReply::default()
            });
            report.managed_memory
        };
        let policy = managed_value(POLICY_SETTINGS_SOURCE);
        let folder = Some(managed.path());
        let reason = memory_restriction(session_id, true, policy, folder)
            .await
            .expect("the policy prevents the change");
        assert!(
            reason
                .as_str()
                .contains(managed_file.to_str().expect("the path is text"))
        );
        assert_eq!(managed_value("userSettings"), None);
        assert_eq!(
            memory_restriction(session_id, false, policy, folder).await,
            None
        );
        assert_eq!(
            memory_restriction(session_id, true, None, folder).await,
            None
        );
    }
}

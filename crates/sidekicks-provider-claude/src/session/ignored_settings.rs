//! The settings a Claude Code process runs without, raised as the session's `settingsIgnored`
//! notices in Claude Code's own words: each file or key its `get_settings` reply says it dropped,
//! asked as the process starts and again after each settings file's change; a managed
//! `cleanupPeriodDays` below the daemon's retention; an `autoMemoryEnabled` in force other than the
//! session's set `Auto memory` switch; and each malformed entry `claude doctor` says it skipped
//! while the rest of its file loaded, which no reply names. A notice on the account folder's copy
//! of the person's settings names the person's own file. Each start's reading, and each start that
//! fails before its process is followed, begins with the notice that ends every earlier start's,
//! posted where one may stand; a reading of an earlier start's process posts nothing once a later
//! start began. A notice is posted once while it stands; one a later reading no longer carries is
//! let go with the notice that its file loads cleanly, so its return raises it again. A settings
//! change is read again after a quiet second.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::events::{
    SessionNotice, SessionNoticePostedPayload, SettingsIgnoredAtKeyNotice, SettingsIgnoredKind,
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
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::spawn_sources::ClaudeSettingsSourcesReading;
use crate::session::ignored_settings::doctor::{
    ClaudeDoctorReadings, hash_claude_settings_content,
};
use crate::session::memory::CLAUDE_AUTO_MEMORY_SETTING;
use crate::session::person_files::ClaudePersonFiles;
use crate::session::settings_file::read_claude_managed_setting;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeSettingsReply, FLAG_SETTINGS_SOURCE, POLICY_SETTINGS_SOURCE,
};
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
    /// The effective `autoMemoryEnabled`, where the reply carries a boolean.
    pub(crate) auto_memory_enabled: Option<bool>,
    /// The source whose `autoMemoryEnabled` is in force; `None` where no source sets it.
    pub(crate) auto_memory_source: Option<String>,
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

/// One process whose settings are read: where it reads them from, the build it runs, the
/// `Auto memory` switch it started with, its start and the session's notices.
pub(crate) struct ClaudeSettingsWatch {
    session_id: SessionId,
    channel: Arc<dyn ClaudeProcessChannel>,
    sources: ClaudeSettingsSourcesReading,
    executable: Arc<ResolvedProviderExecutable>,
    // The session's switch as the process started with it; `None` where never set.
    auto_memory: Option<bool>,
    // Set as the process is followed; never 0.
    start: u64,
    // Counts the settings changes, so only the last of a burst is read.
    changes: AtomicU64,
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

/// A standing notice, by the file and the key it names.
type ClaudeNoticePlace = (Option<FilesystemPath>, Option<ComposedText>);

/// The notices a session's starts raised that still stand, by the reading that last carried each;
/// whether the daemon knows what stands, which it does not before the session's first reading
/// since the daemon started; the start whose readings post, 0 for none; whether that start's
/// first reading began; and the settings content the newest doctor reading is of.
#[derive(Default)]
struct ClaudeRaisedSettingsNotices {
    by_reply: Vec<SettingsIgnoredAtKeyNotice>,
    by_doctor: Vec<SettingsIgnoredAtKeyNotice>,
    is_known: bool,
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
    let auto_memory_enabled = reply
        .effective
        .as_ref()
        .and_then(|effective| effective.get(CLAUDE_AUTO_MEMORY_SETTING))
        .and_then(Value::as_bool);
    ClaudeSettingsReport {
        dropped,
        retention: find_deciding_source(reply, CLAUDE_CLEANUP_PERIOD_SETTING, Value::as_f64),
        auto_memory_enabled,
        auto_memory_source: find_deciding_source(reply, CLAUDE_AUTO_MEMORY_SETTING, Value::as_bool)
            .map(|(source, _)| source),
    }
}

// The source whose value of `key` is in force, as `reply` lists them, and that value as `select`
// takes it; `None` where no source sets it. Claude Code lists its sources lowest first, so the
// last that sets the key decides.
fn find_deciding_source<Setting>(
    reply: &ClaudeSettingsReply,
    key: &str,
    select: impl Fn(&Value) -> Option<Setting>,
) -> Option<(String, Setting)> {
    reply
        .sources
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .find_map(|source| {
            let value = select(source.get("settings")?.get(key)?)?;
            Some((source.get("source")?.as_str()?.to_owned(), value))
        })
}

impl ClaudeSettingsWatch {
    /// A watch of the process on `channel`, reading its settings from `sources`, running `claude
    /// doctor` on `executable` and checking its effective auto memory against `auto_memory`, the
    /// session's switch as the process started with it.
    pub(crate) fn new(
        session_id: SessionId,
        channel: Arc<dyn ClaudeProcessChannel>,
        sources: ClaudeSettingsSourcesReading,
        executable: ResolvedProviderExecutable,
        auto_memory: Option<bool>,
    ) -> Self {
        Self {
            session_id,
            channel,
            sources,
            executable: Arc::new(executable),
            auto_memory,
            start: 0,
            changes: AtomicU64::new(0),
            notices: Arc::default(),
        }
    }
}

impl ClaudeIgnoredSettings {
    /// No watch yet; each notice is posted through `dispatch`, each `claude doctor` run starts on
    /// `spawner`, and the daemon's own settings files under `data_folder` are never reported.
    pub(crate) fn new(
        spawner: Spawner,
        dispatch: Arc<dyn InboundDispatch>,
        data_folder: &Path,
    ) -> Self {
        Self {
            doctor: ClaudeDoctorReadings::new(spawner),
            dispatch,
            daemon_private_files_folder: compose_claude_private_files_folder(data_folder),
            starts: AtomicU64::new(0),
            sessions: Mutex::default(),
        }
    }

    /// Follows `watch`'s process in place of the session's earlier one: ends the earlier start's
    /// notices and raises what its start's `report` names, then, in the background, what `claude
    /// doctor` reports of its settings.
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

    /// Ends the earlier start's notices for a start of the session that failed before its
    /// process was followed, in the background, so no earlier process's reading posts after it;
    /// a session whose earlier process still runs, as under a fork that failed, keeps them.
    pub(crate) fn end_failed_start(self: &Arc<Self>, session_id: SessionId) {
        let notices = {
            let mut sessions = lock(&self.sessions);
            let session = sessions.entry(session_id).or_default();
            if session.watch.is_some() {
                return;
            }
            Arc::clone(&session.notices)
        };
        let ignored = Arc::clone(self);
        tokio::spawn(async move {
            let posts = notices.lock().await.end_start(session_id);
            ignored.post_notices(session_id, posts).await;
        });
    }

    /// Reads the session's settings again once the settings files stayed unchanged for a quiet
    /// second after a change, in the background: its process's `get_settings` reply, then `claude
    /// doctor` once more where the content is new. A reply that cannot be read is recorded and
    /// leaves the notices as they stand.
    pub(crate) fn read_again(self: &Arc<Self>, session_id: SessionId) {
        let Some(watch) = lock(&self.sessions)
            .get(&session_id)
            .and_then(|session| session.watch.clone())
        else {
            return;
        };
        let change = watch.changes.fetch_add(1, Ordering::Relaxed) + 1;
        let ignored = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(SETTINGS_QUIET_TIME).await;
            if watch.changes.load(Ordering::Relaxed) != change {
                return;
            }
            match watch
                .channel
                .send_control_request(ClaudeControlRequest::GetSettings {})
                .await
            {
                Ok(answer) => {
                    let reply = ClaudeSettingsReply::read(answer.response.as_deref());
                    let report = read_claude_settings_report(&reply);
                    ignored.raise_from_reply(&watch, &report).await;
                }
                Err(error) => record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session_id,
                    "a settings read after a settings file changed",
                    &error,
                ),
            }
            ignored.raise_from_doctor(&watch).await;
        });
    }

    /// Stops following the session's process once it ended; its notices stand until the next
    /// start's reading.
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

    // Posts each notice `report` raises that is not standing yet, unless a later start began.
    async fn raise_from_reply(&self, watch: &ClaudeSettingsWatch, report: &ClaudeSettingsReport) {
        let mut raised = watch.notices.lock().await;
        if raised.start != watch.start {
            return;
        }
        let sources = watch.sources.sources();
        let mut notices =
            self.dropped_setting_notices(watch.session_id, &report.dropped, sources.person_files());
        let managed_settings_folder = sources.managed_settings_folder;
        if let Some(notice) =
            retention_notice(watch.session_id, report, managed_settings_folder).await
        {
            notices.push(notice);
        }
        if let Some(notice) = auto_memory_notice(
            watch.session_id,
            watch.auto_memory,
            report,
            managed_settings_folder,
        )
        .await
        {
            notices.push(notice);
        }
        let posts = raised.take_fresh(watch.session_id, ClaudeSettingsReader::Reply, notices);
        self.post_notices(watch.session_id, posts).await;
    }

    // Posts each entry `claude doctor` reports of the watch's settings content that no notice
    // carries yet, unless the content changed while it ran, a newer content of the same files
    // replaced its run, or a later start began.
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
                sources.project_folder.working_folder,
            )
        };
        let Some(entries) = reading.await else {
            return;
        };
        let mut raised = watch.notices.lock().await;
        if raised.start != watch.start || raised.doctor_content != Some(settings.content) {
            return;
        }
        let notices =
            self.dropped_setting_notices(watch.session_id, &entries, sources.person_files());
        let posts = raised.take_fresh(watch.session_id, ClaudeSettingsReader::Doctor, notices);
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

    // The notice of each dropped setting: its file, the person's own for the copy `person_files`
    // stands in for, its key where one was named, and Claude Code's words. A file of the daemon's
    // own, or one named by no absolute path (the inline settings a one-shot command takes), is
    // never reported.
    fn dropped_setting_notices(
        &self,
        session_id: SessionId,
        dropped: &[ClaudeDroppedSetting],
        person_files: ClaudePersonFiles<'_>,
    ) -> Vec<SettingsIgnoredAtKeyNotice> {
        dropped
            .iter()
            .filter(|dropped| {
                let file = Path::new(&dropped.file);
                file.is_absolute() && !file.starts_with(&self.daemon_private_files_folder)
            })
            .map(|dropped| SettingsIgnoredAtKeyNotice {
                session_id,
                kind: SettingsIgnoredKind::Value,
                provider: DESCRIPTOR.provider_id(),
                file: FilesystemPath::new(person_files.name_as_person(&dropped.file)).ok(),
                key: ComposedText::new(dropped.key.clone()),
                line: None,
                text: read_provider_words(&dropped.message),
            })
            .collect()
    }
}

// The notice for a retention in force below the daemon's, set by a source other than the daemon's
// own, naming the managed file in `managed_settings_folder` that sets it where that source is the
// managed one and the daemon can read every managed file; a managed folder that cannot be read is
// recorded, and the notice then names no file.
async fn retention_notice(
    session_id: SessionId,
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
        file,
        key: ComposedText::new(CLAUDE_CLEANUP_PERIOD_SETTING.to_owned()),
        line: None,
        text: None,
    })
}

// The notice for a process whose effective `autoMemoryEnabled` in `report` differs from
// `auto_memory`, the session's set switch, naming the managed file in `managed_settings_folder`
// that sets the value in force where the deciding source is the managed one and the daemon can
// read every managed file. A switch never set, or a reply carrying no value, raises none.
async fn auto_memory_notice(
    session_id: SessionId,
    auto_memory: Option<bool>,
    report: &ClaudeSettingsReport,
    managed_settings_folder: Option<&Path>,
) -> Option<SettingsIgnoredAtKeyNotice> {
    let switch = auto_memory?;
    let effective = report
        .auto_memory_enabled
        .filter(|effective| *effective != switch)?;
    let mut file = None;
    if report.auto_memory_source.as_deref() == Some(POLICY_SETTINGS_SOURCE)
        && let Some(folder) = managed_settings_folder
    {
        file = find_deciding_managed_file(
            session_id,
            folder,
            CLAUDE_AUTO_MEMORY_SETTING,
            Value::as_bool,
            |value| *value == effective,
        )
        .await;
    }
    Some(SettingsIgnoredAtKeyNotice {
        session_id,
        kind: SettingsIgnoredKind::Value,
        provider: DESCRIPTOR.provider_id(),
        file,
        key: ComposedText::new(CLAUDE_AUTO_MEMORY_SETTING.to_owned()),
        line: None,
        text: None,
    })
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
        .and_then(|setting| FilesystemPath::new(setting.file.to_string_lossy().into_owned()).ok())
}

// The notice that `file` loads cleanly, or, with no file, that a new reading of every file began.
fn settings_loaded(
    session_id: SessionId,
    file: Option<FilesystemPath>,
) -> SessionNoticePostedPayload {
    SessionNoticePostedPayload::Notice(SessionNotice::SettingsLoaded {
        session_id,
        provider: DESCRIPTOR.provider_id(),
        file,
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

    // Lets no reading post, for a start that failed: what a notice of this daemon's stands is
    // ended, and nothing is posted where none stands, so no start is told that never read.
    fn end_start(&mut self, session_id: SessionId) -> Vec<SessionNoticePostedPayload> {
        self.begin_start(0);
        self.has_reading_begun = true;
        if self.standing().is_empty() {
            return Vec::new();
        }
        self.by_reply.clear();
        self.by_doctor.clear();
        vec![settings_loaded(session_id, None)]
    }

    // What `reader`'s new `notices` post, in order: at a start's first reading, the notice that
    // ends every earlier start's notices, where one may stand; then, for each file a let-go notice
    // named, that the file loads cleanly, followed by the notices still standing on it, since the
    // newest notice of a file is the one that stands (every one where a let-go notice named no
    // file); then each notice no standing notice carried before, each place once.
    fn take_fresh(
        &mut self,
        session_id: SessionId,
        reader: ClaudeSettingsReader,
        notices: Vec<SettingsIgnoredAtKeyNotice>,
    ) -> Vec<SessionNoticePostedPayload> {
        let mut posts = Vec::new();
        if !self.has_reading_begun {
            self.has_reading_begun = true;
            if !self.is_known || !self.standing().is_empty() {
                posts.push(settings_loaded(session_id, None));
            }
            self.is_known = true;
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
        let standing = self.standing();
        let mut cleared: Vec<Option<FilesystemPath>> = Vec::new();
        for (file, key) in &before {
            let is_let_go = !standing
                .iter()
                .any(|notice| notice.file == *file && notice.key == *key);
            if is_let_go && !cleared.contains(file) {
                cleared.push(file.clone());
            }
        }
        // A notice naming no file is ended only by a reading that ends them all.
        if cleared.contains(&None) {
            cleared = vec![None];
        }
        let mut posted: Vec<ClaudeNoticePlace> = Vec::new();
        for file in cleared {
            let is_on_file =
                |notice: &&SettingsIgnoredAtKeyNotice| file.is_none() || notice.file == file;
            posts.push(settings_loaded(session_id, file.clone()));
            for notice in standing.iter().filter(is_on_file) {
                posted.push(place_of(notice));
                posts.push(SessionNoticePostedPayload::SettingsIgnoredAtKey(
                    notice.clone(),
                ));
            }
        }
        posts.extend(
            standing
                .into_iter()
                .filter(|notice| {
                    let place = place_of(notice);
                    !before.contains(&place) && !posted.contains(&place)
                })
                .map(SessionNoticePostedPayload::SettingsIgnoredAtKey),
        );
        posts
    }

    // Every standing notice, each place once, the reply's first.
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
    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::wire::text::ComposedText;
    use sidekicks_provider::driver::test_registry::new_session_id;

    use super::{ClaudeSettingsReport, POLICY_SETTINGS_SOURCE, auto_memory_notice};
    use crate::session::memory::CLAUDE_AUTO_MEMORY_SETTING;

    // A set switch the process runs against raises the notice at its key, naming the managed file
    // where the managed source decides the value in force and no file where another does; an
    // equal value or a switch never set raises none. Killed by a missing check, by one that names
    // no file, by one that names the managed file whichever source decides, and by one that
    // raises for an equal value or a switch never set.
    #[tokio::test]
    async fn an_outranked_auto_memory_switch_raises_its_notice_with_the_managed_file() {
        let managed = tempfile::tempdir().expect("a managed settings folder");
        let managed_file = managed.path().join("managed-settings.json");
        std::fs::write(
            &managed_file,
            json!({CLAUDE_AUTO_MEMORY_SETTING: false}).to_string(),
        )
        .expect("the managed file is written");
        let session_id = new_session_id();
        let report_from = |source: &str| ClaudeSettingsReport {
            auto_memory_enabled: Some(false),
            auto_memory_source: Some(source.to_owned()),
            ..ClaudeSettingsReport::default()
        };
        let managed_report = report_from(POLICY_SETTINGS_SOURCE);
        let user_report = report_from("userSettings");
        let folder = Some(managed.path());

        let outranked = auto_memory_notice(session_id, Some(true), &managed_report, folder)
            .await
            .expect("an outranked switch raises its notice");
        let by_another_source = auto_memory_notice(session_id, Some(true), &user_report, folder)
            .await
            .expect("a switch another source outranks raises its notice");
        let equal = auto_memory_notice(session_id, Some(false), &managed_report, folder).await;
        let never_set = auto_memory_notice(session_id, None, &managed_report, folder).await;

        assert_eq!(
            outranked.key,
            ComposedText::new(CLAUDE_AUTO_MEMORY_SETTING.to_owned())
        );
        assert_eq!(
            outranked.file,
            FilesystemPath::new(managed_file.to_string_lossy().into_owned()).ok()
        );
        assert_eq!(by_another_source.file, None);
        assert_eq!(equal, None);
        assert_eq!(never_set, None);
    }
}

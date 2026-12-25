//! The malformed entries `claude doctor` reports Claude Code skipped while the rest of their file
//! loaded, which no `get_settings` reply names: one run at a time in the daemon, in the folder of
//! the session that asked first, on its build and home, its `Invalid settings` block read from its
//! output and kept, for each set of settings files an open session reads, for the newest content
//! alone.

use std::collections::HashMap;
use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::missing_entry::MissingEntry;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::OutputTail;

use super::ClaudeDroppedSetting;
use crate::session::rules::{
    CLAUDE_SHARED_SETTINGS_FILE, CLAUDE_USER_SETTINGS_FILE, list_claude_local_settings_files,
    settings_path,
};
use crate::session::settings_file::{
    ClaudeSettingsSources, list_managed_settings_files, read_settings_bytes,
};
use crate::spawn::one_shot_command::{ClaudeCommandInput, run_claude_one_shot};
use crate::spawn::own_setup::ClaudeOwnSetup;

/// The arguments after the Claude Code command that print its checks.
const CLAUDE_DOCTOR_ARGUMENTS: [&str; 1] = ["doctor"];

/// How long one doctor run may take before it is ended; its checks take about 5.5 s.
const CLAUDE_DOCTOR_TIMEOUT: Duration = Duration::from_secs(60);

/// How much of the doctor's output is kept, in code points: its tail as a terminal shows it, far
/// more than its report holds.
const CLAUDE_DOCTOR_OUTPUT_MAX_LEN: usize = 65_536;

/// The line that opens the doctor's list of the settings it skipped.
const INVALID_SETTINGS_HEADING: &str = "Invalid settings";

/// What opens each entry of the list.
const ENTRY_MARKER: &str = "- ";

/// What parts an entry's place from Claude Code's words.
const PLACE_SEPARATOR: &str = ": ";

/// What parts an entry's file from its key.
const FILE_KEY_SEPARATOR: &str = " \u{203a} ";

/// One doctor reading, shared by every session on the same settings content; `None` where a newer
/// content of the same files was asked for before its run began, so it never ran.
pub(crate) type ClaudeDoctorReading =
    Shared<BoxFuture<'static, Option<Arc<[ClaudeDroppedSetting]>>>>;

/// The settings a session's Claude Code reads: which files, as one hash of their paths, and what
/// they hold, as one hash of the build that reads them and each file's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeSettingsContent {
    /// The files, by path.
    pub(crate) files: blake3::Hash,
    /// The build and what the files hold.
    pub(crate) content: blake3::Hash,
}

/// The `claude doctor` readings: one run at a time in the daemon, each waiting run of a set of
/// files replaced by a newer content of them, and only each set's newest reading kept while an
/// open session reads that set, so every session on one content shares one run and the map holds
/// at most one reading per open session.
pub(crate) struct ClaudeDoctorReadings {
    spawner: Spawner,
    own_setup: Arc<ClaudeOwnSetup>,
    // Held across each run; tokio's lock hands it on in the order it was asked for.
    run_turn: Arc<tokio::sync::Mutex<()>>,
    newest: Arc<Mutex<ClaudeNewestDoctorReadings>>,
}

/// Each set of files' newest reading, by the order it was asked for, and the set each open session
/// last asked a reading of.
#[derive(Default)]
struct ClaudeNewestDoctorReadings {
    asked: u64,
    by_files: HashMap<blake3::Hash, ClaudeNewestDoctorReading>,
    files_of_session: HashMap<SessionId, blake3::Hash>,
}

/// A set of files' newest reading: of which content, its place in the order asked, and the run.
struct ClaudeNewestDoctorReading {
    content: blake3::Hash,
    asked: u64,
    reading: ClaudeDoctorReading,
}

impl ClaudeNewestDoctorReadings {
    // Marks `session_id` a reader of `files`, dropping the reading of the set it read before where
    // no other session reads that one.
    fn note_reader(&mut self, session_id: SessionId, files: blake3::Hash) {
        if let Some(earlier) = self.files_of_session.insert(session_id, files)
            && earlier != files
        {
            self.drop_unread(earlier);
        }
    }

    // Drops `files`' reading where no open session reads that set.
    fn drop_unread(&mut self, files: blake3::Hash) {
        if !self.files_of_session.values().any(|read| *read == files) {
            self.by_files.remove(&files);
        }
    }
}

impl ClaudeDoctorReadings {
    /// No reading yet; each run starts on `spawner`.
    pub(crate) fn new(spawner: Spawner, own_setup: Arc<ClaudeOwnSetup>) -> Self {
        Self {
            spawner,
            own_setup,
            run_turn: Arc::default(),
            newest: Arc::default(),
        }
    }

    /// The entries `claude doctor` reports for `settings`, which `session_id` reads: a content not
    /// yet read runs `executable`'s doctor, pinned to its account where it runs on `account_home`,
    /// in `working_folder` in the background once the runs
    /// before it ended, unless a newer content of the same files is asked for first or no open
    /// session reads those files any longer, and every later reading of it, and every one while it
    /// waits or runs, shares that run. A run that fails or passes its time limit is logged and
    /// reads as no entries.
    pub(crate) fn read(
        &self,
        session_id: SessionId,
        settings: ClaudeSettingsContent,
        executable: &Arc<ResolvedProviderExecutable>,
        account_home: Option<&Path>,
        working_folder: &Path,
    ) -> ClaudeDoctorReading {
        let mut newest = lock(&self.newest);
        newest.note_reader(session_id, settings.files);
        if let Some(held) = newest.by_files.get(&settings.files)
            && held.content == settings.content
        {
            return held.reading.clone();
        }
        newest.asked += 1;
        let asked = newest.asked;
        let spawner = self.spawner.clone();
        let own_setup = Arc::clone(&self.own_setup);
        let executable = Arc::clone(executable);
        let account_home = account_home.map(Path::to_path_buf);
        let working_folder = working_folder.to_path_buf();
        let run_turn = Arc::clone(&self.run_turn);
        let newest_readings = Arc::clone(&self.newest);
        // Spawned, so the run finishes and is kept even when no session waits for it.
        let run = tokio::spawn(async move {
            let _turn = run_turn.lock().await;
            // A set no open session reads any longer has no reading to replace it.
            let is_replaced = lock(&newest_readings)
                .by_files
                .get(&settings.files)
                .is_none_or(|held| held.asked > asked);
            if is_replaced {
                return None;
            }
            Some(
                run_claude_doctor(
                    &spawner,
                    &own_setup,
                    &executable,
                    account_home.as_deref(),
                    &working_folder,
                )
                .await,
            )
        });
        let reading = async move {
            match run.await {
                Ok(entries) => entries.map(Arc::from),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the claude doctor run ended before its report was read"
                    );
                    Some(Arc::from([]))
                }
            }
        }
        .boxed()
        .shared();
        newest.by_files.insert(
            settings.files,
            ClaudeNewestDoctorReading {
                content: settings.content,
                asked,
                reading: reading.clone(),
            },
        );
        reading
    }

    /// Forgets the closed session `session_id`, dropping the reading of its set of files where no
    /// other open session reads that set.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        let mut newest = lock(&self.newest);
        if let Some(files) = newest.files_of_session.remove(&session_id) {
            newest.drop_unread(files);
        }
    }
}

/// The settings a session's Claude Code reads: each settings file `sources` names that is there,
/// by its path, the config folder's copy of the person's file in place of theirs since the doctor
/// reads the copy, and as content the build that reads them, then each such file by its path and
/// bytes, one the daemon cannot read by its path alone. A file that is not there adds nothing, so
/// sessions whose folders hold no settings of their own share one reading. A managed drop-in
/// folder that cannot be listed adds no file, as it adds none to Claude Code's settings.
pub(crate) async fn hash_claude_settings_content(
    sources: &ClaudeSettingsSources<'_>,
    build: &Path,
) -> ClaudeSettingsContent {
    let mut files = Vec::new();
    if let Some(folder) = sources.managed_settings_folder {
        files.extend(list_managed_settings_files(folder, &mut Vec::new()).await);
    }
    files.extend(list_claude_local_settings_files(
        &sources.project_folder,
        sources.home_folder,
        sources.path_rules,
    ));
    files.push(settings_path(
        sources.project_folder.working_folder,
        CLAUDE_SHARED_SETTINGS_FILE,
    ));
    files.push(sources.config_folder.join(CLAUDE_USER_SETTINGS_FILE));
    let mut paths = blake3::Hasher::new();
    let mut content = blake3::Hasher::new();
    // A path holds no NUL, so one ends each path.
    content.update(build.as_os_str().as_encoded_bytes());
    content.update(&[0]);
    for file in files {
        let bytes = match read_settings_bytes(&file).await.none_if_missing() {
            Ok(None) => continue,
            Ok(Some(bytes)) => Some(bytes),
            Err(_unreadable) => None,
        };
        for hasher in [&mut paths, &mut content] {
            hasher.update(file.as_os_str().as_encoded_bytes());
            hasher.update(&[0]);
        }
        if let Some(bytes) = bytes {
            content.update(&bytes.len().to_le_bytes());
            content.update(&bytes);
        }
    }
    ClaudeSettingsContent {
        files: paths.finalize(),
        content: content.finalize(),
    }
}

// Runs the doctor and reads its block; a run that cannot start, cannot be waited for or passes
// its time limit is logged and reads as no entries. The doctor exits 0 whatever it found, so its
// exit is not read.
async fn run_claude_doctor(
    spawner: &Spawner,
    own_setup: &ClaudeOwnSetup,
    executable: &ResolvedProviderExecutable,
    account_home: Option<&Path>,
    working_folder: &Path,
) -> Vec<ClaudeDroppedSetting> {
    let mut output = OutputTail::<CLAUDE_DOCTOR_OUTPUT_MAX_LEN>::new();
    let ran = tokio::time::timeout(CLAUDE_DOCTOR_TIMEOUT, async {
        if executable.guest.is_none()
            && let Some(home) = account_home
        {
            own_setup
                .hand_over_for(home, None)
                .await
                .map_err(crate::lifecycle::internal)?;
        }
        run_claude_one_shot(
            spawner,
            executable,
            &CLAUDE_DOCTOR_ARGUMENTS,
            account_home,
            working_folder,
            Some(&mut |chunk: &[u8]| output.push(chunk)),
            ClaudeCommandInput::Closed,
        )
        .await
        .map_err(crate::lifecycle::internal)
    })
    .await;
    match ran {
        Ok(Ok(_ended)) => read_invalid_settings(&output.into_text()),
        Ok(Err(error)) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "claude doctor did not run, so the settings entries it reports go unreported"
            );
            Vec::new()
        }
        Err(_) => {
            tracing::warn!(
                "claude doctor ran past its time limit and was ended, so the settings entries it \
                 reports go unreported"
            );
            Vec::new()
        }
    }
}

// The entries of the doctor's `Invalid settings` block in `output`, its tail as a terminal shows
// it: `- <file> › <key>: <words>` for one key, `- <file>: <words>` for a whole file. A suggestion
// under an entry is passed over, and the block ends at its first blank line.
fn read_invalid_settings(output: &str) -> Vec<ClaudeDroppedSetting> {
    let mut lines = output.lines().map(str::trim);
    if !lines.any(|line| line == INVALID_SETTINGS_HEADING) {
        return Vec::new();
    }
    lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| read_entry(line.strip_prefix(ENTRY_MARKER)?))
        .collect()
}

// One entry after its marker; `None` for one naming no place.
fn read_entry(entry: &str) -> Option<ClaudeDroppedSetting> {
    let (place, message) = entry.split_once(PLACE_SEPARATOR)?;
    let (file, key) = place.split_once(FILE_KEY_SEPARATOR).unwrap_or((place, ""));
    Some(ClaudeDroppedSetting {
        file: file.to_owned(),
        key: key.to_owned(),
        message: message.to_owned(),
    })
}

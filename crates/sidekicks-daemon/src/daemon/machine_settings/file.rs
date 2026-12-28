//! The machine's settings file, read and written by the daemon, its only writer. Every read goes to
//! disk, so the daemon holds no copy that could drift from the file, and a file broken while the
//! daemon runs is found at its next read. Each save also writes the same bytes to the file's last
//! good copy beside it. A missing file gets the defaults without touching that copy or announcing
//! a repair. A broken file, one that is not JSON or that the schema refuses, is kept
//! beside it with `.bad` after its name, and the last good copy is put back in its place, or the
//! defaults when the copy is missing or broken too. A repair always leaves Remote Control,
//! automatic account switching and automatic continuation off.
//! Each reading names the repair source until the next change so the window can report it.
//! An atomic replacement leaves either the broken file or the repaired one after a crash.
//! A copy that is there but cannot be read is left as it stands. A repair whose writes fail still
//! reads as the settings it would put back, since they are known, with the broken file left in
//! place and no repair kept, and a change made meanwhile keeps the broken file's bytes before it
//! writes over it, failing as the repair did; the first such reading since a write succeeded is
//! logged at warn and announced, so every listener holds what a read answers, and later ones are
//! logged at debug. A write whose bytes are in place but whose folder could not be flushed counts
//! as made, since every read sees it. Reads, writes and repairs run one at a time, so a change
//! never interleaves with another and a new listener's first reading is never older than a change
//! announced after it.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::machine::settings::{
    AccountSwitchPolicy, BackupSettingsChange, BranchNamePattern, LastLeadModel,
    MACHINE_SETTINGS_FILE_PATH_SEGMENTS, MachineSettings, MachineSettingsChange,
    MachineSettingsReading, NotificationSettingsChange, ProjectBranchPatternRefusedDetails,
    ProviderCommandPathValues, ProviderKnobValues, ProviderSettingValues, RemoteControlApprovals,
    SettingsFileRepair, SettingsFileRepairCause, SettingsFileRepairSource, StoredMachineSettings,
    VoiceSettingsChange, parse_machine_settings_file,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::stream::latest_value::{LatestValueOutlet, LatestValueOutlets};
use sidekicks_platforms::{PathRules, create_private_folder, entry_identity};
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::file::atomic_write::{AtomicWriteError, write_file_atomically};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use tokio::sync::watch;

// Readable and writable by the person alone: an environment row's value can carry a proxy's
// credentials.
const SETTINGS_FILE_MODE: u32 = 0o600;
/// Added to the file's name for the copy each save leaves beside it.
pub(crate) const LAST_GOOD_COPY_EXTENSION: &str = "last-good";
/// Added to the file's name: the broken file a repair keeps beside it, replacing an older one.
pub(crate) const BROKEN_FILE_EXTENSION: &str = "bad";

/// Why the settings file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MachineSettingsFileError {
    /// An internal caller bypassed the signed Remote Control admission.
    #[error("Remote Control requires an approved sign-in")]
    MissingApproval,
    /// Another window selected a different recipient or transport.
    #[error("the mailbox changed")]
    MailboxChanged,
    /// The provider's account choices changed after the edit began.
    #[error("the account switching policy changed")]
    AccountSwitchingChanged,
    /// The file could not be read.
    #[error("the machine settings file could not be read")]
    Read(#[source] io::Error),
    /// The file's folder could not be made private.
    #[error("the machine settings file's folder could not be made")]
    Folder(#[source] io::Error),
    /// The chosen folder cannot safely receive backups.
    #[error("the backup folder cannot be used: {0}")]
    BackupFolder(#[source] io::Error),
    /// The file could not be written.
    #[error(transparent)]
    Write(#[from] AtomicWriteError),
    /// The change's branch-name pattern does not hold its title placeholder exactly once.
    #[error("the machine settings change's branch-name pattern is refused: {0:?}")]
    BranchNamePattern(ProjectBranchPatternRefusedDetails),
}

/// The settings file with its read, write and repair rules.
pub(crate) struct MachineSettingsFile {
    file_path: PathBuf,
    /// The copy each save leaves beside the file, which a repair puts back.
    last_good_copy_path: PathBuf,
    /// Where a repair keeps the broken file.
    broken_file_path: PathBuf,
    /// The repair made since the last change; the lock runs every operation one at a time.
    repair: tokio::sync::Mutex<Option<SettingsFileRepair>>,
    /// Every listener's outlet and in-process reader's channel.
    listeners: Mutex<Listeners>,
    /// Whether a repair's write, or the defaults' over a missing file, failed with no write
    /// succeeding since.
    repair_write_failure_episode: FailureEpisode,
    /// Whether the last good copy failed to read or write with none succeeding since.
    last_good_copy_failure_episode: FailureEpisode,
    /// Whether a folder flush failed with none succeeding since.
    folder_flush_failure_episode: FailureEpisode,
}

#[derive(Default)]
struct Listeners {
    outlets: LatestValueOutlets<MachineSettingsReading>,
    /// All in-process readers share the latest successful reading.
    settings: Option<watch::Sender<MachineSettings>>,
    /// A latest-value watch may coalesce off and on. Remember uninterrupted opt-ins separately.
    auto_continue_epochs: BTreeMap<ProviderId, u64>,
    latest_auto_continue_epoch: u64,
}

impl Listeners {
    fn track_continuation(&mut self, settings: &MachineSettings) {
        let previous = std::mem::take(&mut self.auto_continue_epochs);
        for policy in &settings.account_switching {
            if policy.auto_continue {
                let epoch = previous.get(&policy.provider).copied().unwrap_or_else(|| {
                    self.latest_auto_continue_epoch += 1;
                    self.latest_auto_continue_epoch
                });
                self.auto_continue_epochs
                    .insert(policy.provider.clone(), epoch);
            }
        }
    }
}

/// The provider members of the settings file, the only ones a change through
/// [`MachineSettingsFile::update_provider`] can reach and the ones `machine.settings.update` never
/// does.
pub(crate) struct ProviderSettingsMembers<'settings> {
    /// The values set on each provider's declared Settings rows.
    pub(crate) settings: &'settings mut ProviderSettingValues,
    /// Each provider's command path per place.
    pub(crate) command_paths: &'settings mut ProviderCommandPathValues,
    /// Each provider's knobs.
    pub(crate) knobs: &'settings mut ProviderKnobValues,
}

// The file as read, with the broken file's bytes when a repair could not keep them, which the next
// change keeps before it writes over the file.
struct DiskReading {
    reading: MachineSettingsReading,
    pending_lead_session: Option<SessionId>,
    remote_approvals: RemoteControlApprovals,
    unkept_broken_file: Option<Vec<u8>>,
}

// What reading the last good copy found.
enum LastGoodCopy {
    // The copy parsed.
    Settings(Box<StoredMachineSettings>),
    // Missing or broken, so the next write replaces it.
    Unusable,
    // There but unreadable, so it is left as it stands for a later read.
    Unreadable,
}

// What writing the settings a repair puts back over a broken file, or the defaults over a missing
// one, did.
enum RepairWrite {
    Written,
    // The write failed; `is_first` when no failed one came before it since a write succeeded.
    Failed { is_first: bool },
}

/// The settings file under the person's `home_folder`, in the daemon's data folder.
pub(crate) fn machine_settings_file_path(home_folder: &Path) -> PathBuf {
    MACHINE_SETTINGS_FILE_PATH_SEGMENTS
        .iter()
        .fold(home_folder.to_path_buf(), |path, segment| {
            path.join(segment)
        })
}

impl MachineSettingsFile {
    /// The settings file at `file_path`, [`machine_settings_file_path`] in the daemon.
    pub(crate) fn new(file_path: PathBuf) -> Self {
        Self {
            last_good_copy_path: file_path.with_added_extension(LAST_GOOD_COPY_EXTENSION),
            broken_file_path: file_path.with_added_extension(BROKEN_FILE_EXTENSION),
            file_path,
            repair: tokio::sync::Mutex::new(None),
            listeners: Mutex::default(),
            repair_write_failure_episode: FailureEpisode::default(),
            last_good_copy_failure_episode: FailureEpisode::default(),
            folder_flush_failure_episode: FailureEpisode::default(),
        }
    }

    /// The file as it stands, with the repair made since the last change, if any. Fails with
    /// [`MachineSettingsFileError::Read`] when the file cannot be read; a missing or broken file
    /// whose repair cannot be written reads as the settings the repair would have put back.
    pub(crate) async fn read(&self) -> Result<MachineSettingsReading, MachineSettingsFileError> {
        let mut repair = self.repair.lock().await;
        Ok(self.read_from_disk(&mut repair).await?.reading)
    }

    /// Commit the account selection while its policy still matches the file. Returns `None` if
    /// the policy changed and fails as [`Self::read`] does. Only the registry write runs under
    /// the settings lock. The caller must keep any further settings reads outside `commit`.
    pub(crate) async fn commit_if_policy_matches<T>(
        &self,
        expected: &AccountSwitchPolicy,
        commit: impl Future<Output = T>,
    ) -> Result<Option<T>, MachineSettingsFileError> {
        let mut repair = self.repair.lock().await;
        let settings = self.read_from_disk(&mut repair).await?.reading.settings;
        if settings.account_switch_policy(&expected.provider) != Some(expected) {
            return Ok(None);
        }
        drop(settings);
        let committed = commit.await;
        drop(repair);
        Ok(Some(committed))
    }

    /// Read the private owners under the same repair lock as every settings update.
    /// Fails as [`Self::read`] does.
    pub(crate) async fn remote_approvals(
        &self,
    ) -> Result<RemoteControlApprovals, MachineSettingsFileError> {
        let mut repair = self.repair.lock().await;
        Ok(self.read_from_disk(&mut repair).await?.remote_approvals)
    }

    /// Commit a signed decision and its local switch together. Fails as [`Self::update`] does.
    pub(crate) async fn change_remote(
        &self,
        change: impl FnOnce(&mut RemoteControlApprovals) + Send,
    ) -> Result<MachineSettings, MachineSettingsFileError> {
        self.write_change(|stored| {
            let before = stored.remote_approvals.clone();
            change(&mut stored.remote_approvals);
            let active = stored.remote_approvals.active.is_some();
            let changed =
                before != stored.remote_approvals || stored.settings.remote_control != active;
            stored.settings.remote_control = active;
            Ok(changed)
        })
        .await
    }

    /// Inspect an atomic settings snapshot for a cancelable listing, even without a service
    /// holding the data lock. A missing file selects defaults. Only the writer may repair damage.
    pub(crate) async fn read_without_repair(
        &self,
    ) -> Result<MachineSettings, MachineSettingsFileError> {
        read_within_ceiling(&self.file_path, |path| {
            let file = FileSnapshot::read(path, MAX_MESSAGE_BYTES, |_| Ok(())).none_if_missing()?;
            match file {
                None => Ok(MachineSettings::default()),
                Some(file) => parse_settings_file(&file.bytes).map_err(|cause| {
                    tracing::debug!(?cause, "the machine settings snapshot was invalid");
                    io::Error::from(io::ErrorKind::InvalidData)
                }),
            }
        })
        .await
        .map_err(MachineSettingsFileError::Read)
    }

    /// Writes `change` over the file as it stands, clears the repair and tells every listener.
    /// Fails on a changed mailbox or account policy, a refused backup folder or branch pattern, with
    /// [`MachineSettingsFileError::Folder`] or [`MachineSettingsFileError::Write`] when the change
    /// cannot be written, or when a broken file a repair could not keep cannot be kept now, and as
    /// [`Self::read`] does.
    pub(crate) async fn update(
        &self,
        change: MachineSettingsChange,
    ) -> Result<MachineSettings, MachineSettingsFileError> {
        if let MachineSettingsChange::Backup(BackupSettingsChange::Folder(Some(destination))) =
            &change
        {
            let data = self
                .file_path
                .parent()
                .expect("the settings have a data folder")
                .to_owned();
            read_within_ceiling(Path::new(destination.as_str()), move |folder| {
                if !PathRules::NATIVE.is_absolute(&folder.to_string_lossy())
                    || !entry_identity(folder)?.is_folder
                {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                crate::data_acts::erase::storage::check_backup_folder(&data, folder)
            })
            .await
            .map_err(MachineSettingsFileError::BackupFolder)?;
        }
        self.write_change(|stored| apply_change(stored, change))
            .await
    }

    /// Keeps an explicit pick. When only effort was picked, the first launch
    /// supplies its model. Until then other drafts still see the last complete pair.
    pub(crate) async fn keep_lead_pick(
        &self,
        session_id: SessionId,
        pick: LastLeadModel,
        use_provider_model: bool,
    ) -> Result<(), MachineSettingsFileError> {
        if !use_provider_model {
            self.update(MachineSettingsChange::LastLeadModel(Some(pick)))
                .await?;
            return Ok(());
        }
        self.write_change(|stored| {
            if pick.effort.is_some() {
                stored.pending_lead_session = Some(session_id);
            } else if stored.pending_lead_session == Some(session_id) {
                stored.pending_lead_session = None;
            } else {
                return Ok(false);
            }
            Ok(true)
        })
        .await?;
        Ok(())
    }

    /// Finishes only the pending pick. A later choice or reset wins even
    /// when an older session opens after a service restart.
    pub(crate) async fn keep_resolved_effort(
        &self,
        session_id: SessionId,
        pick: LastLeadModel,
    ) -> Result<(), MachineSettingsFileError> {
        self.write_change(|stored| {
            if stored.pending_lead_session != Some(session_id) {
                return Ok(false);
            }
            if pick.effort.is_some() {
                return apply_change(stored, MachineSettingsChange::LastLeadModel(Some(pick)));
            }
            stored.pending_lead_session = None;
            Ok(true)
        })
        .await?;
        Ok(())
    }

    /// Applies `change` to the provider members of the file as it stands, writes it with every
    /// other member as it was, clears the repair and tells every listener: the file's one writer of
    /// those members. Fails with [`MachineSettingsFileError::Folder`] or
    /// [`MachineSettingsFileError::Write`] when the change cannot be written, and as [`Self::read`]
    /// does.
    pub(crate) async fn update_provider(
        &self,
        change: impl FnOnce(ProviderSettingsMembers<'_>) + Send,
    ) -> Result<MachineSettings, MachineSettingsFileError> {
        self.write_change(|stored| {
            let settings = &mut stored.settings;
            change(ProviderSettingsMembers {
                settings: &mut settings.provider_settings,
                command_paths: &mut settings.provider_command_paths,
                knobs: &mut settings.provider_knobs,
            });
            Ok(true)
        })
        .await
    }

    // Reads and conditionally changes the full file under one lock. Only a committed
    // change clears the repair and reaches listeners.
    async fn write_change<Change>(
        &self,
        change: Change,
    ) -> Result<MachineSettings, MachineSettingsFileError>
    where
        Change: FnOnce(&mut StoredMachineSettings) -> Result<bool, MachineSettingsFileError> + Send,
    {
        let mut repair = self.repair.lock().await;
        let current = self.read_from_disk(&mut repair).await?;
        let mut stored = StoredMachineSettings {
            settings: current.reading.settings,
            pending_lead_session: current.pending_lead_session,
            remote_approvals: current.remote_approvals,
        };
        if !change(&mut stored)? {
            return Ok(stored.settings);
        }
        self.put_back(current.unkept_broken_file.as_deref(), &stored, true)
            .await?;
        let settings = stored.settings;
        *repair = None;
        self.announce(&MachineSettingsReading {
            settings: settings.clone(),
            repair: None,
        });
        Ok(settings)
    }

    /// Sends the file as it stands through `outlet`, then every later reading, until the answered
    /// detach runs. Fails as [`Self::read`] does, with nothing followed.
    pub(crate) async fn follow(
        self: &Arc<Self>,
        outlet: LatestValueOutlet<MachineSettingsReading>,
    ) -> Result<impl FnOnce() + Send + use<>, MachineSettingsFileError> {
        let mut repair = self.repair.lock().await;
        outlet.send(self.read_from_disk(&mut repair).await?.reading);
        let id = self.lock_listeners().outlets.attach(outlet);
        let file: Weak<Self> = Arc::downgrade(self);
        Ok(move || {
            if let Some(file) = file.upgrade() {
                file.lock_listeners().outlets.detach(id);
            }
        })
    }

    /// A receiver holding the settings as they stand and each later change, which any number of
    /// the service's own readers clone: the web address's sender drops its waiting messages the
    /// moment its switch goes off, keep-awake follows its switches from it, and each spawn reads
    /// its `Every project` rows from it. Fails as [`Self::read`] does.
    pub(crate) async fn watch(
        &self,
    ) -> Result<watch::Receiver<MachineSettings>, MachineSettingsFileError> {
        let mut repair = self.repair.lock().await;
        if let Some(sender) = &self.lock_listeners().settings {
            return Ok(sender.subscribe());
        }
        let reading = self.read_from_disk(&mut repair).await?.reading;
        let mut listeners = self.lock_listeners();
        listeners.track_continuation(&reading.settings);
        let (sender, settings) = watch::channel(reading.settings);
        listeners.settings = Some(sender);
        Ok(settings)
    }

    /// The current uninterrupted opt-in since the settings watch opened, or none when off.
    pub(crate) fn auto_continue_epoch(&self, provider: &ProviderId) -> Option<u64> {
        self.lock_listeners()
            .auto_continue_epochs
            .get(provider)
            .copied()
    }

    /// The newest opt-in already seen when an interruption arrives, before resolving its provider.
    pub(crate) fn latest_auto_continue_epoch(&self) -> u64 {
        self.lock_listeners().latest_auto_continue_epoch
    }

    async fn read_from_disk(
        &self,
        repair: &mut Option<SettingsFileRepair>,
    ) -> Result<DiskReading, MachineSettingsFileError> {
        let file_text = match tokio::fs::read(&self.file_path).await {
            Ok(file_text) => file_text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let settings = StoredMachineSettings::default();
                let reading = match self.write_repair(None, &settings, false).await {
                    RepairWrite::Written => {
                        *repair = None;
                        let reading = reading_of(settings.settings, None);
                        self.announce(&reading);
                        reading
                    }
                    RepairWrite::Failed { is_first } => {
                        self.unwritten_repair(settings.settings, repair, is_first)
                    }
                };
                return Ok(DiskReading {
                    reading,
                    pending_lead_session: None,
                    remote_approvals: RemoteControlApprovals::default(),
                    unkept_broken_file: None,
                });
            }
            Err(error) => return Err(MachineSettingsFileError::Read(error)),
        };
        let cause = match parse_stored_file(&file_text) {
            Ok(mut settings) => {
                if !settings.settings.remote_control {
                    settings.remote_approvals.disable();
                }
                return Ok(DiskReading {
                    reading: reading_of(settings.settings, repair.as_ref()),
                    pending_lead_session: settings.pending_lead_session,
                    remote_approvals: settings.remote_approvals,
                    unkept_broken_file: None,
                });
            }
            Err(cause) => cause,
        };
        let copy = self.read_last_good_copy().await;
        let should_write_copy = !matches!(copy, LastGoodCopy::Unreadable);
        let (mut settings, restored_from) = match copy {
            LastGoodCopy::Settings(settings) => (*settings, SettingsFileRepairSource::LastGoodCopy),
            LastGoodCopy::Unusable | LastGoodCopy::Unreadable => (
                StoredMachineSettings::default(),
                SettingsFileRepairSource::Defaults,
            ),
        };
        // A failed copy write can leave a stale opt-in beside a newer, disabled file.
        settings.settings.remote_control = false;
        settings.remote_approvals.disable();
        for policy in &mut settings.settings.account_switching {
            policy.enabled = false;
            policy.auto_continue = false;
        }
        if let RepairWrite::Failed { is_first } = self
            .write_repair(Some(&file_text), &settings, should_write_copy)
            .await
        {
            return Ok(DiskReading {
                reading: self.unwritten_repair(settings.settings, repair, is_first),
                pending_lead_session: settings.pending_lead_session,
                remote_approvals: settings.remote_approvals,
                unkept_broken_file: Some(file_text),
            });
        }
        *repair = Some(SettingsFileRepair {
            repaired_at: WireInstant::now(),
            cause,
            restored_from,
        });
        let reading = reading_of(settings.settings, repair.as_ref());
        self.announce(&reading);
        Ok(DiskReading {
            reading,
            pending_lead_session: settings.pending_lead_session,
            remote_approvals: settings.remote_approvals,
            unkept_broken_file: None,
        })
    }

    // What the last good copy holds; a copy that cannot be read for another cause than its
    // absence is logged.
    async fn read_last_good_copy(&self) -> LastGoodCopy {
        match tokio::fs::read(&self.last_good_copy_path).await {
            Ok(copy_text) => match parse_stored_file(&copy_text) {
                Ok(settings) => LastGoodCopy::Settings(Box::new(settings)),
                Err(_) => LastGoodCopy::Unusable,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => LastGoodCopy::Unusable,
            Err(error) => {
                self.log_last_good_copy_failure(
                    &error,
                    "the machine settings file's last good copy could not be read; the defaults \
                     are put back and the copy is left as it stands",
                );
                LastGoodCopy::Unreadable
            }
        }
    }

    // Writes the settings a repair puts back over a broken file, or the defaults over a missing
    // one, and answers whether it did. A failed write fails no read, since the settings are known;
    // the first since a write succeeded is logged at warn, later ones at debug, so a folder that
    // keeps refusing grows the log once.
    async fn write_repair(
        &self,
        broken_file: Option<&[u8]>,
        settings: &StoredMachineSettings,
        should_write_copy: bool,
    ) -> RepairWrite {
        let Err(error) = self
            .put_back(broken_file, settings, should_write_copy)
            .await
        else {
            return RepairWrite::Written;
        };
        let is_first = self.repair_write_failure_episode.is_first_failure();
        let error = &error as &(dyn Error + 'static);
        if is_first {
            tracing::warn!(
                error,
                "the machine settings file could not be repaired; the settings it would put back \
                 are read as they stand"
            );
        } else {
            tracing::debug!(
                error,
                "the machine settings file still could not be repaired"
            );
        }
        RepairWrite::Failed { is_first }
    }

    // Keeps a broken file's bytes beside it, when there is one, then writes `settings` over it, so
    // the broken file is never overwritten unless its bytes were kept.
    async fn put_back(
        &self,
        broken_file: Option<&[u8]>,
        settings: &StoredMachineSettings,
        should_write_copy: bool,
    ) -> Result<(), MachineSettingsFileError> {
        if let Some(folder) = self.file_path.parent() {
            create_private_folder(folder).map_err(MachineSettingsFileError::Folder)?;
        }
        if let Some(broken_file) = broken_file {
            self.write_file(&self.broken_file_path, broken_file.to_vec())
                .await?;
        }
        self.write(settings, should_write_copy).await
    }

    // The reading of settings a repair could not put on disk, which carries no repair since none
    // was made; the first since a write succeeded is announced, as the listeners may hold other
    // settings.
    fn unwritten_repair(
        &self,
        settings: MachineSettings,
        repair: &mut Option<SettingsFileRepair>,
        is_first: bool,
    ) -> MachineSettingsReading {
        *repair = None;
        let reading = reading_of(settings, None);
        if is_first {
            self.announce(&reading);
        }
        reading
    }

    // A reader sees the old file or the new one, never half of either. The last good copy, when
    // `should_write_copy`, is written after the file, so it never holds settings the file failed to
    // take. A copy that cannot be written fails no write, since the file holds the change: the
    // older copy stays, the most of the person's settings a later repair can put back.
    async fn write(
        &self,
        settings: &StoredMachineSettings,
        should_write_copy: bool,
    ) -> Result<(), MachineSettingsFileError> {
        let mut contents =
            serde_json::to_vec_pretty(settings).expect("the settings serialize as JSON");
        contents.push(b'\n');
        self.write_file(&self.file_path, contents.clone()).await?;
        self.repair_write_failure_episode.mark_succeeded();
        if !should_write_copy {
            return Ok(());
        }
        match self.write_file(&self.last_good_copy_path, contents).await {
            Ok(()) => self.last_good_copy_failure_episode.mark_succeeded(),
            Err(error) => self.log_last_good_copy_failure(
                &error,
                "the machine settings file's last good copy could not be written; the older copy \
                 stays",
            ),
        }
        Ok(())
    }

    // Writes `contents` over `file_path` in the settings file's folder, which must exist. Bytes in
    // place whose folder could not be flushed count as written, since every read sees them; that
    // is logged, the first since a flush succeeded at warn and later ones at debug.
    async fn write_file(
        &self,
        file_path: &Path,
        contents: Vec<u8>,
    ) -> Result<(), AtomicWriteError> {
        match write_file_atomically(file_path, contents, SETTINGS_FILE_MODE).await {
            Ok(()) => {
                self.folder_flush_failure_episode.mark_succeeded();
                Ok(())
            }
            Err(error @ AtomicWriteError::FlushFolder { .. }) => {
                let error = &error as &(dyn Error + 'static);
                if self.folder_flush_failure_episode.is_first_failure() {
                    tracing::warn!(
                        error,
                        "a machine settings file is written, but its folder could not be flushed"
                    );
                } else {
                    tracing::debug!(
                        error,
                        "a machine settings folder still could not be flushed"
                    );
                }
                Ok(())
            }
            Err(
                error @ (AtomicWriteError::Write { .. } | AtomicWriteError::Interrupted { .. }),
            ) => Err(error),
        }
    }

    // Logs a failed read or write of the last good copy, the first since one succeeded at warn
    // and later ones at debug.
    fn log_last_good_copy_failure(&self, error: &(dyn Error + 'static), message: &'static str) {
        if self.last_good_copy_failure_episode.is_first_failure() {
            tracing::warn!(error, "{message}");
        } else {
            tracing::debug!(error, "{message}");
        }
    }

    fn announce(&self, reading: &MachineSettingsReading) {
        let sender = {
            let mut listeners = self.lock_listeners();
            listeners.track_continuation(&reading.settings);
            listeners.outlets.send(reading);
            listeners.settings.clone()
        };
        if let Some(sender) = sender {
            sender.send_if_modified(|current| {
                if *current == reading.settings {
                    return false;
                }
                current.clone_from(&reading.settings);
                true
            });
        }
    }

    fn lock_listeners(&self) -> std::sync::MutexGuard<'_, Listeners> {
        // A panic while the list was held leaves a list still whole.
        lock(&self.listeners)
    }
}

/// The workspace's reads of the settings: the file as it stands, its repair left to the page.
impl MachineSettingsReader for MachineSettingsFile {
    fn read_machine_settings(
        &self,
    ) -> BoxFuture<'_, Result<MachineSettings, Box<dyn Error + Send + Sync>>> {
        async move {
            self.read()
                .await
                .map(|reading| reading.settings)
                .map_err(Into::into)
        }
        .boxed()
    }
}

/// Reads the file as settings without repairing a broken file or creating a missing one.
pub(crate) fn parse_settings_file(
    file_text: &[u8],
) -> Result<MachineSettings, SettingsFileRepairCause> {
    parse_stored_file(file_text).map(|stored| stored.settings)
}

fn parse_stored_file(file_text: &[u8]) -> Result<StoredMachineSettings, SettingsFileRepairCause> {
    match serde_json::from_slice(file_text) {
        Err(_) => Err(SettingsFileRepairCause::Unparsable),
        Ok(file_json) => match parse_machine_settings_file(file_json) {
            Ok(settings) => Ok(settings),
            Err(_) => Err(SettingsFileRepairCause::SchemaRefused),
        },
    }
}

fn reading_of(
    settings: MachineSettings,
    repair: Option<&SettingsFileRepair>,
) -> MachineSettingsReading {
    MachineSettingsReading {
        settings,
        repair: repair.cloned(),
    }
}

// Apply the change to the latest file under its lock. Return false to skip an unchanged write.
fn apply_change(
    stored: &mut StoredMachineSettings,
    change: MachineSettingsChange,
) -> Result<bool, MachineSettingsFileError> {
    let settings = &mut stored.settings;
    match change {
        MachineSettingsChange::UpdatesAutomatic(value) => settings.updates_automatic = value,
        MachineSettingsChange::ProviderUpdatesAutomatic(value) => {
            settings.provider_updates_automatic = value;
        }
        MachineSettingsChange::KeepCrashReports(value) => settings.keep_crash_reports = value,
        MachineSettingsChange::EditorId(value) => settings.editor_id = value,
        MachineSettingsChange::CommandApprovals(value) => settings.command_approvals = value,
        MachineSettingsChange::CommitTextModel(value) => settings.commit_text_model = value,
        MachineSettingsChange::DefaultCheckout(value) => settings.default_checkout = value,
        MachineSettingsChange::NewSessionCarriesLastModel(value) => {
            settings.new_session_carries_last_model = value;
        }
        MachineSettingsChange::LastLeadModel(value) => {
            stored.pending_lead_session = None;
            settings.last_lead_model = value;
        }
        MachineSettingsChange::KeepAccountsFresh(value) => settings.keep_accounts_fresh = value,
        MachineSettingsChange::StartUsageWindowsAutomatically(value) => {
            settings.start_usage_windows_automatically = value;
        }
        MachineSettingsChange::WakeForWindowStart(value) => settings.wake_for_window_start = value,
        MachineSettingsChange::AccountSwitching { expected, policy } => {
            let policies = &mut settings.account_switching;
            let existing = policies
                .iter_mut()
                .find(|row| row.provider == policy.provider);
            if existing.as_deref() != expected.as_ref() {
                return Err(MachineSettingsFileError::AccountSwitchingChanged);
            }
            if let Some(existing) = existing {
                if *existing == policy {
                    return Ok(false);
                }
                *existing = policy;
            } else {
                policies.push(policy);
            }
        }
        MachineSettingsChange::LowerCreditModelDismissed(value) => {
            settings.lower_credit_model_dismissed = value;
        }
        MachineSettingsChange::KeepAwakeWhileAgentWorks(value) => {
            settings.keep_awake_while_agent_works = value;
        }
        MachineSettingsChange::KeepAwakeForOtherDevices(value) => {
            settings.keep_awake_for_other_devices = value;
        }
        // The lifecycle alone can write the switch and the matching receipt together.
        MachineSettingsChange::RemoteControl(_) => {
            return Err(MachineSettingsFileError::MissingApproval);
        }
        MachineSettingsChange::Notifications(change) => {
            let preferences = &mut settings.notifications;
            match change {
                NotificationSettingsChange::AppIconCount { value } => {
                    preferences.app_icon_count = value;
                }
                NotificationSettingsChange::NotifyOutsideApp { value } => {
                    preferences.notify_outside_app = value;
                }
                NotificationSettingsChange::Banner { kind, value } => {
                    preferences.kinds.set(kind, value);
                }
                NotificationSettingsChange::WebAddress { value } => {
                    preferences.web_address.enabled = value;
                }
                NotificationSettingsChange::WebKind { kind, value } => {
                    preferences.web_address.kinds.set(kind, value);
                }
                NotificationSettingsChange::After { value } => {
                    preferences.email_digest.after = value;
                }
                NotificationSettingsChange::Mailbox { expected, change } => {
                    let digest = &mut preferences.email_digest;
                    if !digest.same_mailbox(&expected) {
                        return Err(MachineSettingsFileError::MailboxChanged);
                    }
                    sidekicks_session::attention::delivery::digest::apply_mailbox_change(
                        digest, change,
                    );
                }
            }
        }
        MachineSettingsChange::RememberSiteData(value) => settings.remember_site_data = value,
        MachineSettingsChange::BrowserToolsForAgents(value) => {
            settings.browser_tools_for_agents = value;
        }
        MachineSettingsChange::SandboxBackgroundBrowser(value) => {
            settings.sandbox_background_browser = value;
        }
        MachineSettingsChange::ScreenReaderMode(value) => settings.screen_reader_mode = value,
        MachineSettingsChange::EnvironmentRows(value) => settings.environment_rows = value,
        MachineSettingsChange::Backup(change) => match change {
            BackupSettingsChange::Automatic(value) => settings.backup.automatic = value,
            BackupSettingsChange::Folder(folder) => settings.backup.folder = folder,
        },
        MachineSettingsChange::BranchNamePattern(value) => {
            settings.branch_name_pattern = BranchNamePattern::new(value)
                .map_err(MachineSettingsFileError::BranchNamePattern)?;
        }
        MachineSettingsChange::CloneFolder(value) => settings.clone_folder = value,
        MachineSettingsChange::Voice(change) => match change {
            VoiceSettingsChange::Mode(mode) => settings.voice.mode = mode,
            VoiceSettingsChange::DictationLanguage(language) => {
                settings.voice.dictation_language = language;
            }
        },
    }
    Ok(true)
}

#[cfg(test)]
mod tests;

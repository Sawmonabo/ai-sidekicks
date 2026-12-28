//! The folder an account read of a provider runs on: made under the daemon's data folder for the
//! one read and removed once the read has answered or been dropped.

use std::borrow::Cow;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{
    FileFacts, HeldFolder, PathRules, RegularFileChange, ReplacementMode, Spawner,
    check_mount_path, entry_identity, file_facts_of, open_file_identity, real_path,
};
use sidekicks_std::file::{BlockingStepError, run_on_blocking_thread};
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use crate::driver::ProviderDescriptor;
use crate::driver::contract::error::DriverError;
use crate::wsl::{GuestHome, GuestReadCheck, GuestReadFolder};

mod recovery;
mod socket;

pub use socket::PrivateSocket;

/// The private home created for a calibration launch on the provider's disk.
pub const CALIBRATION_HOME: &str = "home";
/// The catalog selected for this run alone.
pub const CALIBRATION_CATALOG: &str = "catalog.json";

/// A temporary working folder owned by one account operation, removed when the owner drops.
pub struct ReadFolder {
    owned: Option<OwnedFolder>,
}

// Drop the host projection before closing the guest's stream, including on cancellation.
struct OwnedFolder {
    selected: ReadFolderSelection,
    cleanup: Cleanup,
}

enum Cleanup {
    Local(Option<recovery::CalibrationMark>),
    Guest(GuestReadFolder),
}

/// Only a registered calibration can request recovery. Ordinary reads supply names alone.
#[derive(Clone, Copy)]
pub(crate) enum ReadFolderPurpose<'a> {
    /// A temporary provider operation.
    Read(&'a [&'a str]),
    /// A private declaration file in the fresh home before the first launch.
    Hooks(&'a [&'a str]),
    /// An isolated measurement on the registered provider's disk.
    Calibration(&'a ProviderDescriptor),
}

/// A guest defers recovery until an active measurement.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadFolderSite {
    /// The daemon's own disk, swept on startup.
    Native,
    /// A distribution, swept only during calibration.
    Guest,
}

/// The original directory entry, shared with a queued launch without transferring cleanup.
#[derive(Clone)]
pub struct ReadFolderSelection(Arc<Selection>, Option<Arc<OnceLock<Vec<HeldInput>>>>);

// Keep the published entry open through dispatch and the caller's final verification.
struct HeldInput {
    kind: ReadInput,
    file: File,
    facts: FileFacts,
}

enum ReadInput {
    Calibration(HeldFolder),
    Private(String, Arc<[u8]>),
}

impl ReadInput {
    fn name(&self) -> &Path {
        Path::new(match self {
            Self::Calibration(_) => CALIBRATION_CATALOG,
            Self::Private(name, _) => name,
        })
    }
}

// Only active callers may open the host projection. A passive read uses the
// distribution's original stream for every check, even if the server disappears.
enum Entry {
    Local(HeldFolder),
    Temporary(HeldFolder, Mutex<NativeReaders>),
    Projected(HeldFolder, GuestReadCheck),
    Passive(GuestReadCheck),
}

// The caller can disappear while its native child is still being recorded.
// Closing the folder excludes later starts. Only the last confirmed reap can
// then take over the caller's cleanup. A lost child receipt leaves it on disk.
#[derive(Default)]
struct NativeReaders {
    active: usize,
    closed: bool,
}

struct Selection {
    path: PathBuf,
    host_path: PathBuf,
    entry: Entry,
    existing: Option<ExistingFolder>,
}

// A selected conversation or calibration directory can gain a mount without changing its name.
struct ExistingFolder {
    root: PathBuf,
    held: HeldFolder,
    target: PathBuf,
}

impl PartialEq for ReadFolderSelection {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ReadFolderSelection {}

impl<'a> ReadFolderPurpose<'a> {
    /// Refuse non-component names or a driver without registered calibration storage.
    pub(crate) fn parents(self) -> io::Result<Cow<'a, [&'a str]>> {
        match self {
            Self::Read(names) | Self::Hooks(names)
                if !names.is_empty() && names.iter().all(|name| is_parent_name(name)) =>
            {
                Ok(Cow::Borrowed(names))
            }
            Self::Read(_) | Self::Hooks(_) => Err(io::ErrorKind::InvalidInput.into()),
            Self::Calibration(provider) => {
                Ok(Cow::Owned(recovery::calibration_runs(provider)?.to_vec()))
            }
        }
    }
}

impl ReadFolderSelection {
    /// An active guest read also pins its host view. A passive one retains only
    /// the name for comparisons and the original guest's check capability.
    pub(crate) async fn project(
        guest: &GuestHome,
        parents: &[&str],
        id: Uuid,
        check: GuestReadCheck,
    ) -> io::Result<Self> {
        let folder = compose_reads_folder(&guest.data, parents).join(id.to_string());
        let (path, host_path) = folder_paths(folder, Some(guest));
        let entry = if crate::wsl::GuestTarget::Selected(guest).running_only() {
            Entry::Passive(check)
        } else {
            let name = host_path.clone();
            run_on_blocking_thread(move || {
                let held = HeldFolder::open(&name)?;
                held.require_named_entry(&name)?;
                Ok::<_, io::Error>(Entry::Projected(held, check))
            })
            .await
            .map_err(io::Error::from)?
        };
        Ok(Self(
            Arc::new(Selection {
                path,
                host_path,
                entry,
                existing: None,
            }),
            Some(Arc::default()),
        ))
    }

    /// Hold an existing directory under the provider's data root without acquiring cleanup.
    /// Blocks on disk and refuses missing, redirected or out-of-tree entries.
    pub fn open_existing(
        data: &Path,
        guest: Option<&GuestHome>,
        folder: PathBuf,
    ) -> io::Result<Self> {
        let root = guest.map_or(data, |guest| guest.data.as_path());
        let relative = folder.strip_prefix(root).map_err(io::Error::other)?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let host_root = guest.map_or_else(|| root.to_owned(), |guest| guest.host_path(root));
        let root = real_path(&host_root)?;
        let existing = ExistingFolder {
            held: HeldFolder::open(&root)?,
            target: root.join(relative),
            root,
        };
        let (path, host_path) = folder_paths(folder, guest);
        let held = HeldFolder::open(&host_path)?;
        let selected = Self(
            Arc::new(Selection {
                path,
                host_path,
                entry: Entry::Local(held),
                existing: Some(existing),
            }),
            None,
        );
        selected.verify_entry()?;
        Ok(selected)
    }

    /// The entry in the provider's path spelling.
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// The host spelling for identity comparisons. Passive guests permit no host I/O.
    pub fn host_path(&self) -> &Path {
        &self.0.host_path
    }

    /// The guest stream owns temporary directories, including calibration inputs.
    pub(crate) fn guest_owned(&self) -> bool {
        matches!(self.0.entry, Entry::Projected(..) | Entry::Passive(_))
    }

    /// Revoke new starts on the guest's original private folder without removing it.
    /// Retry `WouldBlock` while dispatch or child cleanup is in flight. Native or retained
    /// folders, a lost channel and an unconfirmed reap cannot give this receipt.
    pub async fn close_launch_admission(&self) -> io::Result<()> {
        match &self.0.entry {
            Entry::Projected(_, check) | Entry::Passive(check) => {
                check.close_launch_admission().await
            }
            Entry::Local(_) | Entry::Temporary(..) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// The original host handle for operations relative to this folder.
    /// Refuse a guest-only selection, whose stream alone permits access.
    pub fn held(&self) -> io::Result<&HeldFolder> {
        match &self.0.entry {
            Entry::Local(held) | Entry::Temporary(held, _) | Entry::Projected(held, _) => Ok(held),
            Entry::Passive(_) => Err(io::ErrorKind::Unsupported.into()),
        }
    }

    /// Reserve this temporary folder on the spawner, before launching a recorded child.
    /// Reject a late launch after the caller has released the folder.
    pub(crate) fn hold_for_child(&self) -> io::Result<()> {
        let Entry::Temporary(_, readers) = &self.0.entry else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let mut readers = lock(readers);
        if readers.closed {
            return Err(io::ErrorKind::Interrupted.into());
        }
        readers.active += 1;
        Ok(())
    }

    /// Release a recorded native child after its reap or definitive spawn refusal.
    pub(crate) fn release_child(&self) {
        let Entry::Temporary(_, readers) = &self.0.entry else {
            return;
        };
        let mut readers = lock(readers);
        readers.active -= 1;
        if readers.closed && readers.active == 0 {
            drop(readers);
            self.clone().remove_after_drop(None);
        }
    }

    fn close_for_removal(&self) -> bool {
        let Entry::Temporary(_, readers) = &self.0.entry else {
            return true;
        };
        let mut readers = lock(readers);
        readers.closed = true;
        readers.active == 0
    }

    /// Recheck the original entry on its disk. Fail on changes or a guest-only selection.
    pub fn verify_entry(&self) -> io::Result<()> {
        let held = self.held()?;
        if let Some(existing) = &self.0.existing {
            existing.held.require_named_entry(&existing.root)?;
            if real_path(self.host_path())? != existing.target {
                return Err(io::ErrorKind::InvalidData.into());
            }
            check_mount_path(&existing.root, &existing.target)?;
        }
        held.require_named_entry(self.host_path())?;
        for input in self
            .1
            .as_ref()
            .and_then(|inputs| inputs.get())
            .into_iter()
            .flatten()
        {
            match &input.kind {
                ReadInput::Calibration(home) => {
                    home.require_named_entry(&self.host_path().join(CALIBRATION_HOME))?;
                }
                ReadInput::Private(_, expected) => {
                    let (mut file, facts) = held
                        .open_isolated_file(self.host_path(), input.kind.name())?
                        .ok_or(io::ErrorKind::NotFound)?;
                    if facts != input.facts || facts.size != expected.len() as u64 {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    held.verify_private_file(self.host_path(), &file)?;
                    let mut buffer = [0; 8192];
                    for chunk in expected.chunks(buffer.len()) {
                        file.read_exact(&mut buffer[..chunk.len()])?;
                        if &buffer[..chunk.len()] != chunk {
                            return Err(io::ErrorKind::InvalidData.into());
                        }
                    }
                }
            }
            if entry_identity(&self.host_path().join(input.kind.name()))?.identity
                != input.facts.identity
                || file_facts_of(&input.file)? != input.facts
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            held.require_named_entry(self.host_path())?;
        }
        Ok(())
    }

    /// Create both inputs through the original directory on the disk that owns it.
    /// An occupied name or a changed parent refuses the launch.
    pub(crate) async fn prepare_calibration(
        self,
        catalog: impl AsRef<str> + Send + 'static,
    ) -> io::Result<Self> {
        run_on_blocking_thread(move || {
            self.verify_entry()?;
            let path = self.host_path();
            let home = self
                .held()?
                .create_held_private_child(path, CALIBRATION_HOME.as_ref())?;
            let input =
                self.publish_input(ReadInput::Calibration(home), catalog.as_ref().as_bytes())?;
            self.retain_inputs(vec![input])?;
            Ok::<_, io::Error>(self)
        })
        .await
        .map_err(io::Error::from)
    }

    /// Publish the bounded hook declarations in this home only. Refuse an occupied name
    /// or a file that could be read by another account.
    pub(crate) async fn prepare_hooks(self, declarations: Vec<u8>) -> io::Result<Self> {
        run_on_blocking_thread(move || {
            self.prepare_private_inputs(vec![("hooks.json".to_owned(), declarations)])?;
            Ok::<_, io::Error>(self)
        })
        .await
        .map_err(io::Error::from)
    }

    /// Publish one bounded set of private inputs on the owning disk. The original
    /// selection checks the files and their contents again at dispatch. Blocks on disk.
    pub fn prepare_private_inputs(&self, files: Vec<(String, Vec<u8>)>) -> io::Result<()> {
        if files.is_empty()
            || self.guest_owned()
            || self.1.as_ref().is_none_or(|inputs| inputs.get().is_some())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut remaining = sidekicks_platforms::wsl::MAX_FRAME_BYTES;
        for (name, bytes) in &files {
            if !is_parent_name(name) || bytes.is_empty() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            remaining = remaining
                .checked_sub(bytes.len())
                .ok_or(io::ErrorKind::FileTooLarge)?;
        }
        let mut inputs = Vec::with_capacity(files.len());
        for (name, bytes) in files {
            let expected = Arc::<[u8]>::from(bytes);
            let input = ReadInput::Private(name, Arc::clone(&expected));
            inputs.push(self.publish_input(input, &expected)?);
        }
        self.retain_inputs(inputs)
    }

    fn retain_inputs(&self, inputs: Vec<HeldInput>) -> io::Result<()> {
        self.1
            .as_ref()
            .ok_or(io::ErrorKind::InvalidInput)?
            .set(inputs)
            .map_err(|_duplicate_inputs| io::ErrorKind::AlreadyExists)?;
        self.verify_entry()
    }

    fn publish_input(&self, input: ReadInput, contents: &[u8]) -> io::Result<HeldInput> {
        self.verify_entry()?;
        let path = self.host_path();
        let held = self.held()?;
        let mut original = None;
        let created = held.write_regular_file_while(
            path,
            input.name(),
            ReplacementMode::Exact(0o600),
            |file| {
                if matches!(input, ReadInput::Private(..)) {
                    held.verify_private_file(path, file)?;
                }
                file.write_all(contents)?;
                original = Some(file.try_clone()?);
                Ok(())
            },
            || {
                self.verify_entry()?;
                if let ReadInput::Calibration(home) = &input {
                    home.require_named_entry(&path.join(CALIBRATION_HOME))?;
                }
                Ok(RegularFileChange::Create)
            },
        )?;
        if !created {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        // Keep the publishing handle open until the read handle is confirmed.
        self.hold_input(input, Some(original.ok_or(io::ErrorKind::InvalidData)?))
    }

    /// Hold the projected children before the guest confirms its original handles.
    pub(crate) async fn project_calibration(self) -> io::Result<Self> {
        if matches!(self.0.entry, Entry::Passive(_)) {
            return Ok(self);
        }
        run_on_blocking_thread(move || {
            self.verify_entry()?;
            let home = HeldFolder::open(&self.host_path().join(CALIBRATION_HOME))?;
            let input = self.hold_input(ReadInput::Calibration(home), None)?;
            self.retain_inputs(vec![input])?;
            Ok::<_, io::Error>(self)
        })
        .await
        .map_err(io::Error::from)
    }

    fn hold_input(&self, input: ReadInput, published: Option<File>) -> io::Result<HeldInput> {
        self.verify_entry()?;
        let (file, mut facts) = self
            .held()?
            .open_isolated_file(self.host_path(), input.name())?
            .ok_or(io::ErrorKind::NotFound)?;
        if let Some(original) = published {
            if open_file_identity(&original)? != facts.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // Closing the last writing handle can finalize the modification time.
            drop(original);
            facts = file_facts_of(&file)?;
            if facts.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(HeldInput {
            kind: input,
            file,
            facts,
        })
    }

    /// Check the host entry where held and require the original guest's approval
    /// for both projected and passive selections.
    pub async fn verify(&self) -> io::Result<()> {
        if !matches!(self.0.entry, Entry::Passive(_)) {
            self.verify_host_entry().await?;
        }
        match &self.0.entry {
            Entry::Projected(_, check) | Entry::Passive(check) => check.verify().await,
            Entry::Local(_) | Entry::Temporary(..) => Ok(()),
        }
    }

    /// During guest preparation the stream can still be waiting for its inputs.
    /// Only check the original host projection until the guest registers the run.
    pub(crate) async fn verify_host_entry(&self) -> io::Result<()> {
        let selected = self.clone();
        run_on_blocking_thread(move || selected.verify_entry())
            .await
            .map_err(io::Error::from)
    }

    fn remove(mut self, mark: Option<recovery::CalibrationMark>) -> io::Result<()> {
        // Close retained input handles before removing their names.
        self.1 = None;
        if let Some(mark) = &mark {
            mark.verify()?;
        }
        self.held()?.remove_tree(self.host_path(), None)?;
        if let Some(mark) = mark {
            mark.retire()?;
        }
        Ok(())
    }
}

impl ReadFolder {
    /// Make a fresh folder on the provider's disk. Fail on an unsafe parent or lost selection.
    pub async fn create(
        data_folder: &Path,
        guest: Option<(&GuestHome, &Spawner)>,
        reads_folder: &[&str],
    ) -> Result<Self, DriverError> {
        Self::create_for(data_folder, guest, ReadFolderPurpose::Read(reads_folder)).await
    }

    /// Make a private home containing only this read's hook declarations. A guest
    /// must already be running. Fail on unsafe publication or a lost ownership stream.
    pub async fn create_with_hooks(
        data_folder: &Path,
        guest: Option<(&GuestHome, &Spawner)>,
        reads_folder: &[&str],
        declarations: Vec<u8>,
    ) -> Result<Self, DriverError> {
        let mut folder =
            Self::create_for(data_folder, guest, ReadFolderPurpose::Hooks(reads_folder)).await?;
        let owned = folder.owned.as_mut().expect("the read owns its folder");
        let prepared = match &mut owned.cleanup {
            Cleanup::Local(_) => owned
                .selected
                .clone()
                .prepare_hooks(declarations)
                .await
                .map(|selected| owned.selected = selected),
            Cleanup::Guest(guest) => guest.prepare_hooks(&declarations).await,
        };
        prepared.map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(folder)
    }

    /// Hold a recoverable calibration run. Fail if its registered parent or mark is unsafe.
    pub async fn create_calibration(
        data_folder: &Path,
        guest: Option<(&GuestHome, &Spawner)>,
        provider: &ProviderDescriptor,
    ) -> Result<Self, DriverError> {
        Self::create_for(data_folder, guest, ReadFolderPurpose::Calibration(provider)).await
    }

    /// Prepare the selected run and retain its inputs through launch. A guest creates
    /// them on its own disk. Refuse a failed handshake or any change of selection.
    pub async fn prepare_calibration(
        &mut self,
        catalog: Arc<str>,
    ) -> io::Result<ReadFolderSelection> {
        let owned = self.owned.as_mut().expect("the read owns its folder");
        let selected = owned.selected.clone();
        match &mut owned.cleanup {
            Cleanup::Local(Some(_)) => selected.prepare_calibration(catalog).await,
            Cleanup::Local(None) => Err(io::ErrorKind::InvalidInput.into()),
            Cleanup::Guest(guest) => guest.prepare_calibration(selected, &catalog).await,
        }
    }

    async fn create_for(
        data_folder: &Path,
        guest: Option<(&GuestHome, &Spawner)>,
        purpose: ReadFolderPurpose<'_>,
    ) -> Result<Self, DriverError> {
        match guest {
            Some((home, spawner)) => {
                GuestReadFolder::open(spawner, home, purpose)
                    .await
                    .map(|(selected, guest)| Self {
                        owned: Some(OwnedFolder {
                            selected,
                            cleanup: Cleanup::Guest(guest),
                        }),
                    })
            }
            None => Self::create_local(data_folder, purpose, ReadFolderSite::Native)
                .await
                .map(|(folder, _id)| folder),
        }
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// Hold the original local directory or fail on an unsafe parent or failed publication.
    pub(crate) async fn create_local(
        data_folder: &Path,
        purpose: ReadFolderPurpose<'_>,
        site: ReadFolderSite,
    ) -> io::Result<(Self, Uuid)> {
        let reads_folder = purpose.parents()?;
        let calibration = matches!(purpose, ReadFolderPurpose::Calibration(_));
        let id = mint_uuid_v7();
        let parents = compose_reads_folder(Path::new(""), &reads_folder);
        let mut parent = data_folder.to_owned();
        // Build the owner on the blocking thread. If the caller disappears while the
        // directory is being made, dropping its result still runs the same cleanup.
        run_on_blocking_thread(move || {
            if site == ReadFolderSite::Native {
                std::fs::create_dir_all(&parent)?;
            }
            let root = real_path(&parent)?;
            let mut selected_root = None;
            let mut target = root.clone();
            let mut held = HeldFolder::open(&parent)?;
            held.require_named_entry(&root)?;
            for name in &parents {
                let child = parent.join(name);
                let next = match HeldFolder::open(&child) {
                    Ok(existing) => existing,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match held.create_held_private_child(&parent, name) {
                            Ok(created) => created,
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                                HeldFolder::open(&child)?
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                };
                target.push(name);
                // Check the selected branch. The guest data root also contains the Windows mount.
                if real_path(&child)? != target {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                check_mount_path(&root, &target)?;
                held.require_named_entry(&parent)?;
                next.require_named_entry(&target)?;
                if (calibration || site == ReadFolderSite::Guest) && selected_root.is_none() {
                    selected_root = Some(held);
                }
                held = next;
                parent = child;
            }
            if calibration && site == ReadFolderSite::Guest {
                recovery::sweep(&root, &target)?;
                check_mount_path(&root, &target)?;
                held.require_named_entry(&target)?;
            }
            let name = id.to_string();
            let held = held.create_held_private_child(&parent, name.as_ref())?;
            let path = parent.join(name);
            let mut folder = Self {
                owned: Some(OwnedFolder {
                    selected: ReadFolderSelection(
                        Arc::new(Selection {
                            host_path: path.clone(),
                            path,
                            entry: if site == ReadFolderSite::Native && !calibration {
                                Entry::Temporary(held, Mutex::default())
                            } else {
                                Entry::Local(held)
                            },
                            existing: selected_root.map(|held| ExistingFolder {
                                root: root.clone(),
                                held,
                                target: target.join(id.to_string()),
                            }),
                        }),
                        Some(Arc::default()),
                    ),
                    cleanup: Cleanup::Local(None),
                }),
            };
            if calibration {
                let owned = folder.owned.as_mut().expect("the read owns its folder");
                let mark = recovery::record(&root, &target, &owned.selected, id)?;
                owned.cleanup = Cleanup::Local(Some(mark));
            }
            Ok((folder, id))
        })
        .await
        .map_err(io::Error::from)
    }

    /// The folder in the provider's path spelling.
    pub fn path(&self) -> &Path {
        self.owned
            .as_ref()
            .expect("the read owns its folder")
            .selected
            .path()
    }

    /// Keep the same directory identity through a launch. Only this owner removes it.
    pub fn selection(&self) -> ReadFolderSelection {
        self.owned
            .as_ref()
            .expect("the read owns its folder")
            .selected
            .clone()
    }

    /// Require the original folder at its selected name. Fails on a replacement,
    /// a link, a missing folder or an unreadable entry.
    pub async fn verify(&self) -> Result<(), DriverError> {
        self.selection()
            .verify()
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// Leave a local folder on disk when a child may still be using it. Ordinary
    /// reads have no automatic recovery. A guest always controls its own cleanup.
    pub fn leave_unremoved(mut self) {
        if let Some(OwnedFolder {
            cleanup: Cleanup::Local(_),
            ..
        }) = self.owned.take()
        {
            tracing::warn!("a read folder was retained because child exit was unconfirmed");
        }
    }

    /// Remove this operation's folder, returning a changed entry or failed cleanup to the caller.
    pub async fn try_remove(self) -> Result<(), DriverError> {
        self.remove_selected()
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// Remove a read's folder before releasing the account, logging any cleanup failure.
    pub async fn remove(self) {
        let _logged = self.remove_selected().await;
    }

    async fn remove_selected(mut self) -> io::Result<()> {
        let OwnedFolder { selected, cleanup } =
            self.owned.take().expect("the read owns its folder");
        let mark = match cleanup {
            Cleanup::Guest(guest) => {
                drop(selected);
                return guest.remove().await.inspect_err(log_unremoved);
            }
            Cleanup::Local(mark) => mark,
        };
        if !selected.close_for_removal() {
            let error = io::Error::from(io::ErrorKind::WouldBlock);
            log_unremoved(&error);
            return Err(error);
        }
        // The worker outlives a canceled read. Record its refusal even if nobody waits.
        run_on_blocking_thread(move || selected.remove(mark).inspect_err(log_unremoved))
            .await
            .map_err(|error| match error {
                BlockingStepError::Step(error) => error,
                ended @ BlockingStepError::Ended(_) => {
                    let error = io::Error::from(ended);
                    log_unremoved(&error);
                    error
                }
            })
    }
}

/// The folder in `data_folder` that holds each read's own folder under `reads_folder`.
pub fn compose_reads_folder(data_folder: &Path, reads_folder: &[&str]) -> PathBuf {
    reads_folder
        .iter()
        .fold(data_folder.to_path_buf(), |folder, name| folder.join(name))
}

fn is_parent_name(name: &str) -> bool {
    !name.contains(['/', '\\', ':', '\0']) && Path::new(name).file_name().is_some()
}

/// Whether a guest reply or recovery marker names the kind of UUID minted for a read.
pub(crate) fn is_read_id(id: Uuid) -> bool {
    id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122
}

fn folder_paths(folder: PathBuf, guest: Option<&GuestHome>) -> (PathBuf, PathBuf) {
    match guest {
        Some(guest) => {
            let local = PathBuf::from(PathRules::NATIVE.posix_form(&folder));
            let host = guest.host_path(&local);
            (local, host)
        }
        None => (folder.clone(), folder),
    }
}

impl Drop for ReadFolder {
    fn drop(&mut self) {
        let Some(OwnedFolder {
            selected,
            cleanup: Cleanup::Local(mark),
        }) = self.owned.take()
        else {
            return;
        };
        if selected.close_for_removal() {
            selected.remove_after_drop(mark);
        }
    }
}

impl ReadFolderSelection {
    fn remove_after_drop(self, mark: Option<recovery::CalibrationMark>) {
        let remove = move || {
            if let Err(error) = self.remove(mark) {
                log_unremoved(&error);
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            // Dropped off the runtime, where a blocking removal holds no task up.
            Err(_outside_runtime) => remove(),
        }
    }
}

// Logs a removal that failed; the folder's path stays out of the log, since it names the
// person's home.
fn log_unremoved(error: &io::Error) {
    tracing::warn!(
        kind = ?error.kind(),
        "an account read's folder could not be removed"
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{ReadFolder, compose_reads_folder};
    use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;

    // A read the bound drops mid-read leaves no folder behind. Killed by the drop's removal taken
    // away, which leaves the folder and the file the read wrote in it.
    #[tokio::test]
    async fn a_dropped_read_leaves_no_folder() {
        let data_folder = tempfile::tempdir().expect("a data folder");
        let reads_folder = [STAND_IN_PROVIDERS[0].id, "window-start"];

        let folder = ReadFolder::create(data_folder.path(), None, &reads_folder)
            .await
            .expect("the read owns a folder");
        let dropped = tokio::time::timeout(Duration::from_millis(100), async move {
            tokio::fs::write(folder.path().join("session.jsonl"), b"{}")
                .await
                .expect("the read writes into its folder");
            std::future::pending::<()>().await;
        })
        .await;
        assert!(dropped.is_err(), "the read never answers");

        let reads = compose_reads_folder(data_folder.path(), &reads_folder);
        let mut left = 1;
        for _ in 0..500 {
            left = std::fs::read_dir(&reads)
                .expect("the reads' folder stays")
                .count();
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(left, 0, "the dropped read's folder is removed");
    }
}

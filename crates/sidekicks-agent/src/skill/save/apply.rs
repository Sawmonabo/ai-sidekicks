//! The write manifest lives in the daemon database. Only the files being replaced leave their
//! names, by rename into the same volume. Restart never trusts an instruction from a project.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Seek as _, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::skill::{SkillPathRefusedReason, SkillWriteRefusedReason};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, create_new_file, create_new_private_folder, file_mode,
    flush_folder, flush_open_file,
};
use walkdir::WalkDir;

use super::paths::ensure_contained;
use super::{Change, Original};
use crate::library_writes::Operation;
use crate::skill::SkillLibrary;
use crate::skill::folder::{ENTRY, checked_file, inventory};
use crate::skill::name::folder_name;
use crate::skill::record::Record;
use crate::skill::refusal::{internal, path_refused, write_refused};
use crate::wsl::{self, Descriptors, Work};
use evidence::{Version, move_folder, select};

mod evidence;

const PREFIX: &str = ".sidekicks-skills-";
const READY: &str = "ready";
const NEW: &str = "new";

/// A transaction's own staging folder, never a skill.
pub(in crate::skill) fn is_temporary(path: &Path) -> bool {
    path.file_name()
        .and_then(|value| value.to_str())
        .is_some_and(|name| name.starts_with(PREFIX))
}

#[derive(Clone, Serialize, Deserialize)]
struct Journal {
    temporary: PathBuf,
    original: Option<PathBuf>,
    target: PathBuf,
    phase: Phase,
}

#[derive(Clone, Serialize, Deserialize)]
enum Phase {
    Empty,
    Reserved {
        temporary: DirectoryIdentity,
        folder: DirectoryIdentity,
        files: Vec<(PathBuf, [u8; 32])>,
    },
    Staged(Staged),
}

#[derive(Clone, Serialize, Deserialize)]
struct Staged {
    temporary: DirectoryIdentity,
    folder: DirectoryIdentity,
    steps: Vec<Step>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Step {
    from: Option<(PathBuf, Version)>,
    to: Option<PathBuf>,
    written: Option<Version>,
}

impl Operation for Journal {
    const KIND: &'static str = "skill";
}

/// A folder whose published changes could still be reversed by recovery.
#[derive(Serialize, Deserialize)]
pub(in crate::skill) struct Pending {
    original: Option<PathBuf>,
    target: PathBuf,
    identity: DirectoryIdentity,
    temporary: PathBuf,
}

impl Pending {
    /// Check on the owning disk. An unrelated folder at a competing name
    /// remains discoverable, even when a rollback is unresolved.
    pub(in crate::skill) fn disputed(&self, path: &Path) -> bool {
        (path == self.target || self.original.as_deref() == Some(path))
            && self.temporary.join(READY).try_exists().unwrap_or(true)
            && !DirectoryIdentity::read(path).is_ok_and(|identity| identity != self.identity)
    }
}

impl SkillLibrary {
    /// Keep discovery and subsequent edits from treating an unresolved publication
    /// as the final version of a skill.
    pub(in crate::skill) async fn pending_folders(
        &self,
        place: Option<&WslPlace>,
    ) -> Result<Vec<Pending>, HandlerError> {
        let mut folders = Vec::new();
        for (_, journal, committed) in Journal::pending(&self.reads, place).await? {
            if !committed && let Phase::Staged(staged) = journal.phase {
                folders.push(Pending {
                    original: journal.original,
                    target: journal.target,
                    identity: staged.folder,
                    temporary: journal.temporary,
                });
            }
        }
        Ok(folders)
    }

    /// Keep disputed files and their journals available for recovery. An unrelated
    /// skill must remain discoverable even when one folder has changed.
    pub(in crate::skill) async fn recover_writes(
        &self,
        place: Option<&WslPlace>,
    ) -> Result<(), HandlerError> {
        let pending = Journal::pending(&self.reads, place).await?;
        for (id, journal, committed) in pending {
            if uuid::Uuid::parse_str(&id).is_err() {
                return Err(internal("Invalid saved skill write"));
            }
            if let Err(error) = self.finish(place, &id, journal, committed).await {
                tracing::warn!(
                    operation = id,
                    committed,
                    error = &error as &(dyn std::error::Error + 'static),
                    "Could not settle an interrupted skill save"
                );
            }
        }
        Ok(())
    }

    /// Commits the record with its file disposition, so a restart knows which names to keep.
    pub(super) async fn apply(&self, mut plan: Apply) -> Result<(), HandlerError> {
        let owner = plan.record.place.clone();
        let place = owner.as_ref();
        let id = plan.id.clone();
        let mut journal = plan.journal.clone();
        journal.prepare(&self.writer, &id, place).await?;
        let mut committing = false;
        let result = async {
            // No file bytes leave memory until the host can recognize their
            // private folder and their intended contents after a lost reply.
            let reserve = Reserve {
                temporary: journal.temporary.clone(),
                original: journal.original.clone(),
            };
            let (temporary, folder) = wsl::write_skill(&self.spawner, place, &id, reserve).await?;
            plan.journal.phase = Phase::Reserved {
                temporary,
                folder,
                files: std::mem::take(&mut plan.files),
            };
            let previous = std::mem::replace(&mut journal, plan.journal.clone());
            previous.advance(&self.writer, &id, &journal).await?;
            let publish = wsl::write_skill(&self.spawner, place, &id, plan).await?;
            let previous = std::mem::replace(&mut journal, publish.journal.clone());
            previous.advance(&self.writer, &id, &journal).await?;
            let record = wsl::write_skill(&self.spawner, place, &id, publish).await?;
            let commit = Journal::commit(&id);
            committing = true;
            self.writer
                .write(vec![record.save(), commit])
                .await
                .map_err(internal)?;
            Ok::<_, HandlerError>(())
        }
        .await;
        // A missing database acknowledgment does not tell us whether the record
        // committed. Use the same durable disposition as restart recovery.
        let committed = if committing && result.is_err() {
            Journal::pending(&self.reads, place)
                .await?
                .into_iter()
                .find(|(pending, ..)| pending == &id)
                .ok_or_else(|| internal("Missing skill journal"))?
                .2
        } else {
            result.is_ok()
        };
        let complete = self.finish(place, &id, journal, committed).await;
        match (result, complete) {
            (Err(error), Err(cleanup)) => Err(internal(format!(
                "{error}. Could not settle the file changes. {cleanup}"
            ))),
            (result, complete) => result.and(complete),
        }
    }

    async fn finish(
        &self,
        place: Option<&WslPlace>,
        id: &str,
        journal: Journal,
        committed: bool,
    ) -> Result<(), HandlerError> {
        wsl::write_skill(&self.spawner, place, id, Finish { journal, committed }).await?;
        self.writer
            .write(vec![Journal::forget(id)])
            .await
            .map_err(internal)?;
        Ok(())
    }
}

/// A checked edit and its rollback instructions for the disk that owns the folder.
#[derive(Serialize, Deserialize)]
pub(crate) struct Apply {
    id: String,
    journal: Journal,
    record: Record,
    before: Option<Original>,
    changes: Vec<Change>,
    files: Vec<(PathBuf, [u8; 32])>,
}

impl Apply {
    pub(super) fn plan(
        before: Option<Original>,
        record: Record,
        changes: Vec<Change>,
    ) -> Result<Self, HandlerError> {
        let id = mint_uuid_v7().to_string();
        let parent = record.folder.parent().expect("a skill has a root");
        let temporary = parent.join(format!("{PREFIX}{id}"));
        let original = before
            .as_ref()
            .map(|original| original.record.folder.clone());
        let journal = Journal {
            temporary,
            original,
            target: record.folder.clone(),
            phase: Phase::Empty,
        };
        let mut files = Vec::new();
        for (index, change) in changes.iter().enumerate() {
            if change.text.is_some() {
                let mut hash = blake3::Hasher::new();
                change.write_to(
                    journal.original.as_deref().unwrap_or(&record.folder),
                    &mut hash,
                )?;
                files.push((journal.output(index, change), *hash.finalize().as_bytes()));
            }
        }
        Ok(Self {
            id,
            journal,
            record,
            before,
            changes,
            files,
        })
    }
}

impl Change {
    fn write_to(&self, source: &Path, output: &mut impl Write) -> Result<(), HandlerError> {
        let text = self.text.as_ref().expect("a write has text");
        output.write_all(text.as_bytes()).map_err(internal)?;
        if let Some(offset) = self.keep_body_at {
            let mut input = checked_file(source, ENTRY)?;
            input.seek(io::SeekFrom::Start(offset)).map_err(internal)?;
            io::copy(&mut input, output).map_err(internal)?;
        }
        Ok(())
    }
}

/// Establish ownership of empty directories before staging content.
#[derive(Serialize, Deserialize)]
pub(crate) struct Reserve {
    temporary: PathBuf,
    original: Option<PathBuf>,
}

impl Work for Reserve {
    const KIND: wsl::Kind = wsl::Kind::Reserve;
    type Output = (DirectoryIdentity, DirectoryIdentity);

    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        tokio::task::spawn_blocking(move || self.reserve())
            .await
            .map_err(internal)?
            .map_err(internal)
    }
}

impl Reserve {
    fn reserve(&self) -> io::Result<(DirectoryIdentity, DirectoryIdentity)> {
        ensure_contained(&self.temporary)?;
        let root = self
            .temporary
            .parent()
            .expect("a staging folder has a parent");
        if self.original.is_none() {
            let base = root
                .parent()
                .and_then(Path::parent)
                .expect("a new skill has a scope");
            if !base.is_dir() {
                return Err(io::ErrorKind::NotFound.into());
            }
            fs::create_dir_all(root)?;
        }
        create_new_private_folder(&self.temporary)?;
        let held = HeldFolder::open(&self.temporary)?;
        let temporary = DirectoryIdentity::read(&self.temporary)?;
        held.require_identity(&self.temporary, temporary)?;
        let new = self.temporary.join(NEW);
        if self.original.is_none() {
            fs::create_dir(&new)?;
        }
        let folder = DirectoryIdentity::read(self.original.as_ref().unwrap_or(&new))?;
        if temporary.is_ambiguous() || folder.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        flush_folder(&self.temporary)?;
        flush_folder(root)?;
        Ok((temporary, folder))
    }
}

impl Work for Apply {
    const KIND: wsl::Kind = wsl::Kind::Apply;
    type Output = Publish;

    async fn run(self, _: Descriptors) -> Result<Publish, HandlerError> {
        let Self {
            mut journal,
            record,
            before,
            changes,
            ..
        } = self;
        tokio::task::spawn_blocking(move || {
            journal.phase = Phase::Staged(journal.stage(changes)?);
            Ok(Publish {
                journal,
                record,
                before,
            })
        })
        .await
        .map_err(internal)?
    }
}

/// The host has persisted the exact file versions that can now be published.
#[derive(Serialize, Deserialize)]
pub(crate) struct Publish {
    journal: Journal,
    record: Record,
    before: Option<Original>,
}

impl Work for Publish {
    const KIND: wsl::Kind = wsl::Kind::Publish;
    type Output = Record;

    async fn run(self, _: Descriptors) -> Result<Record, HandlerError> {
        let Self {
            journal,
            mut record,
            before,
        } = self;
        tokio::task::spawn_blocking(move || {
            let staged = journal.evidence().map_err(internal)?;
            let _temporary = select(&journal.temporary, staged.temporary).map_err(internal)?;
            if let Some(before) = before {
                if inventory(&before.record)?.revision != before.revision {
                    return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
                }
                journal
                    .replace(&before.record.folder, staged)
                    .map_err(internal)?;
            } else {
                let new = journal.temporary.join(NEW);
                staged.check_creation(&new).map_err(internal)?;
                journal.ready().map_err(internal)?;
                if let Err(error) = move_folder(&new, &journal.target, staged.folder) {
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        return Err(path_refused(
                            folder_name(&journal.target),
                            SkillPathRefusedReason::DuplicatePath,
                        ));
                    }
                    return Err(internal(error));
                }
                staged.check_creation(&journal.target).map_err(internal)?;
            }
            if let Some(hash) = record.last_update.take() {
                let revision = inventory(&record)?.revision;
                record.last_update = Some(super::update_key(&hash, &revision));
            }
            Ok::<_, HandlerError>(record)
        })
        .await
        .map_err(internal)?
    }
}

/// Completes or reverses a file journal on its owning disk.
#[derive(Serialize, Deserialize)]
pub(crate) struct Finish {
    journal: Journal,
    committed: bool,
}

impl Work for Finish {
    const KIND: wsl::Kind = wsl::Kind::Finish;
    type Output = ();

    async fn run(self, _: Descriptors) -> Result<(), HandlerError> {
        tokio::task::spawn_blocking(move || self.journal.finish(self.committed))
            .await
            .map_err(internal)?
            .map_err(internal)
    }
}

impl Journal {
    fn staged(&self, index: usize) -> PathBuf {
        self.temporary.join(format!("next-{index}"))
    }
    fn backup(&self, index: usize) -> PathBuf {
        self.temporary.join(format!("old-{index}"))
    }

    fn evidence(&self) -> io::Result<&Staged> {
        match &self.phase {
            Phase::Staged(staged) => Ok(staged),
            Phase::Empty | Phase::Reserved { .. } => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn output(&self, index: usize, change: &Change) -> PathBuf {
        if self.original.is_some() {
            self.staged(index)
        } else {
            self.temporary.join(NEW).join(
                change
                    .destination
                    .as_ref()
                    .expect("a write has a destination"),
            )
        }
    }

    fn stage(&self, changes: Vec<Change>) -> Result<Staged, HandlerError> {
        let Phase::Reserved {
            temporary,
            folder,
            files,
        } = &self.phase
        else {
            return Err(internal("Missing skill staging reservation"));
        };
        let held = select(&self.temporary, *temporary).map_err(internal)?;
        let new = self.temporary.join(NEW);
        let source = self.original.as_ref().unwrap_or(&new);
        let _source = select(source, *folder).map_err(internal)?;
        let mut files = files.iter();
        let mut steps = Vec::with_capacity(changes.len());
        for change in changes {
            let from = match &change.source {
                Some(path) => {
                    let version = Version::at(&source.join(path)).map_err(internal)?;
                    Some((path.clone(), version))
                }
                None => None,
            };
            let mut written = None;
            if change.text.is_some() {
                let (path, digest) = files
                    .next()
                    .ok_or_else(|| internal("Missing staged path"))?;
                held.require_identity(&self.temporary, *temporary)
                    .map_err(internal)?;
                ensure_contained(path).map_err(internal)?;
                fs::create_dir_all(path.parent().expect("a staged file has a parent"))
                    .map_err(internal)?;
                let mode = match &from {
                    Some((path, _)) => file_mode(&source.join(path)).map_err(internal)? & 0o777,
                    None => 0o644,
                };
                let mut output = create_new_file(path, mode).map_err(internal)?;
                change.write_to(source, &mut output)?;
                flush_open_file(&output).map_err(internal)?;
                drop(output);
                written = Some(Version::planned(path, *digest).map_err(internal)?);
            }
            steps.push(Step {
                from,
                to: change.destination,
                written,
            });
        }
        if self.original.is_none() {
            flush_folder(&new).map_err(internal)?;
        }
        flush_folder(&self.temporary).map_err(internal)?;
        Ok(Staged {
            temporary: *temporary,
            folder: *folder,
            steps,
        })
    }

    fn ready(&self) -> io::Result<()> {
        fs::create_dir(self.temporary.join(READY))?;
        flush_folder(&self.temporary)
    }

    fn replace(&self, folder: &Path, staged: &Staged) -> io::Result<()> {
        let held = select(folder, staged.folder)?;
        self.ready()?;
        for (index, step) in staged.steps.iter().enumerate() {
            if let Some((path, version)) = &step.from {
                held.require_identity(folder, staged.folder)?;
                version.move_to(&folder.join(path), &self.backup(index))?;
            }
        }
        for (index, step) in staged.steps.iter().enumerate() {
            if let Some(path) = &step.to {
                held.require_identity(folder, staged.folder)?;
                let to = folder.join(path);
                ensure_contained(&to)?;
                fs::create_dir_all(to.parent().expect("a skill file has a parent"))?;
                let (from, version) = match &step.written {
                    Some(version) => (self.staged(index), version),
                    None => (self.backup(index), step.original()?),
                };
                version.move_to(&from, &to)?;
            }
        }
        flush_folder(folder)?;
        if self.target != folder {
            move_folder(folder, &self.target, staged.folder)?;
        }
        Ok(())
    }

    fn finish(&self, committed: bool) -> io::Result<()> {
        if matches!(self.phase, Phase::Empty) && !committed {
            // Even if an empty directory was created, its name is not proof
            // of ownership. No staged content was authorized in this phase.
            return Ok(());
        }
        ensure_contained(&self.temporary)?;
        if !self.temporary.try_exists()? {
            return Ok(());
        }
        if let Phase::Reserved {
            temporary,
            folder,
            files,
        } = &self.phase
            && !committed
        {
            let held = select(&self.temporary, *temporary)?;
            let new = self.temporary.join(NEW);
            let child = if self.original.is_some() {
                None
            } else if new.try_exists()? {
                Some(select(&new, *folder)?)
            } else {
                return self.remove_stage(&held);
            };
            for (file, digest) in files {
                if file.try_exists()? {
                    Version::planned(file, *digest)?.discard(file)?;
                }
            }
            if let Some(child) = child {
                discard_parents(&new, files.iter().map(|(file, _)| file.clone()))?;
                child.remove_empty(&new)?;
            }
            return self.remove_stage(&held);
        }
        let staged = self.evidence()?;
        let temporary = select(&self.temporary, staged.temporary)?;
        let ready = self.temporary.join(READY);
        let new = self.temporary.join(NEW);
        if ready.try_exists()? {
            if !committed {
                if let Some(folder) = &self.original {
                    self.rollback(folder, staged)?;
                } else if !new.try_exists()? {
                    staged.check_creation(&self.target)?;
                    move_folder(&self.target, &new, staged.folder)?;
                }
            }
            // A replay during cleanup must never mistake a restored original
            // for the published file or move another folder into staging.
            fs::remove_dir(ready)?;
            flush_folder(&self.temporary)?;
        }
        if self.original.is_none() {
            if !committed && new.try_exists()? {
                staged.discard_creation(&new)?;
            }
        } else {
            for (index, step) in staged.steps.iter().enumerate() {
                if let Some(version) = &step.written {
                    version.discard(&self.staged(index))?;
                }
                if committed && let Some((_, version)) = &step.from {
                    version.discard(&self.backup(index))?;
                }
            }
        }
        self.remove_stage(&temporary)
    }

    fn remove_stage(&self, temporary: &HeldFolder) -> io::Result<()> {
        temporary.remove_empty(&self.temporary)?;
        flush_folder(
            self.temporary
                .parent()
                .expect("a staging folder has a parent"),
        )
    }

    fn rollback(&self, folder: &Path, staged: &Staged) -> io::Result<()> {
        ensure_contained(folder)?;
        let current = if folder != self.target
            && DirectoryIdentity::read(folder).ok() != Some(staged.folder)
        {
            self.target.as_path()
        } else {
            folder
        };
        let held = select(current, staged.folder)?;
        let mut conflict = None;
        for (index, step) in staged.steps.iter().enumerate().rev() {
            held.require_identity(current, staged.folder)?;
            if let Err(error) = self.restore_step(current, index, step) {
                // Paths in a checked request are disjoint. A disputed file
                // must not strand the remaining originals in their backups.
                conflict.get_or_insert(error);
            }
        }
        if let Some(error) = conflict {
            return Err(error);
        }
        if current != folder {
            move_folder(current, folder, staged.folder)?;
        }
        flush_folder(folder)
    }

    fn restore_step(&self, current: &Path, index: usize, step: &Step) -> io::Result<()> {
        let backup = self.backup(index);
        let from = step.from.as_ref().map(|(path, _)| current.join(path));
        if let Some(to) = &step.to {
            let destination = current.join(to);
            ensure_contained(&destination)?;
            if destination.try_exists()? {
                if let Some(version) = &step.written {
                    let next = self.staged(index);
                    if !next.try_exists()?
                        && (from.as_ref() != Some(&destination) || backup.try_exists()?)
                    {
                        version.move_to(&destination, &next)?;
                    }
                } else if !backup.try_exists()?
                    && let Some(source) = &from
                    && !source.try_exists()?
                {
                    step.original()?.move_to(&destination, &backup)?;
                }
            } else if step.written.is_some()
                && !self.staged(index).try_exists()?
                && backup.try_exists()?
            {
                // The replacement left staging but someone removed it.
                // Keep the backup without undoing their deletion.
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        if let Some(source) = from {
            let original = step.original()?;
            if backup.try_exists()? {
                original.move_to(&backup, &source)?;
            } else if &Version::at(&source)? != original {
                // A replacement at the original name is not proof that a
                // previous recovery restored the file.
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(())
    }
}

impl Step {
    fn original(&self) -> io::Result<&Version> {
        self.from
            .as_ref()
            .map(|(_, version)| version)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn creation(&self) -> io::Result<(&Path, &Version)> {
        self.to
            .as_deref()
            .zip(self.written.as_ref())
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }
}

impl Staged {
    // Check every entry, including unlisted and empty directories, before
    // moving a new skill out of sight during rollback.
    fn check_creation(&self, folder: &Path) -> io::Result<()> {
        let held = select(folder, self.folder)?;
        let mut expected = BTreeSet::new();
        for step in &self.steps {
            let (path, version) = step.creation()?;
            let file = folder.join(path);
            if &Version::at(&file)? != version {
                return Err(io::ErrorKind::InvalidData.into());
            }
            expected.extend(
                file.ancestors()
                    .take_while(|path| *path != folder)
                    .map(Path::to_owned),
            );
        }
        for entry in WalkDir::new(folder).follow_root_links(false).min_depth(1) {
            if !expected.remove(entry?.path()) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        if !expected.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.require_identity(folder, self.folder)
    }

    fn discard_creation(&self, folder: &Path) -> io::Result<()> {
        let held = select(folder, self.folder)?;
        let mut files = Vec::new();
        for step in &self.steps {
            let (path, version) = step.creation()?;
            let file = folder.join(path);
            version.discard(&file)?;
            files.push(file);
        }
        discard_parents(folder, files)?;
        held.remove_empty(folder)
    }
}

fn discard_parents(folder: &Path, files: impl IntoIterator<Item = PathBuf>) -> io::Result<()> {
    let mut parents = BTreeSet::new();
    for file in files {
        parents.extend(
            file.ancestors()
                .skip(1)
                .take_while(|path| *path != folder)
                .map(Path::to_owned),
        );
    }
    for parent in parents.into_iter().rev() {
        ensure_contained(&parent)?;
        if parent.try_exists()? {
            fs::remove_dir(parent)?;
        }
    }
    Ok(())
}

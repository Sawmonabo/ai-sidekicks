//! The write manifest lives in the daemon database. Only the files being replaced leave their
//! names, by rename into the same volume. Restart never trusts an instruction from a project.

use std::fs;
use std::io::{self, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::skill::SkillWriteRefusedReason;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    create_new_file, create_new_private_folder, file_mode, flush_folder, flush_open_file,
    remove_tree,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::paths::ensure_contained;
use super::{Change, Original};
use crate::skill::SkillLibrary;
use crate::skill::folder::{ENTRY, checked_file, inventory};
use crate::skill::record::{Record, statement};
use crate::skill::refusal::{internal, write_refused};
use crate::wsl::{self, Descriptors, Work};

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
    steps: Vec<Step>,
    missing: Vec<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Step {
    from: Option<PathBuf>,
    to: Option<PathBuf>,
    written: bool,
}

impl SkillLibrary {
    /// Finishes a committed creation, or undoes an interrupted edit, before the first walk.
    pub(in crate::skill) async fn recover_writes(
        &self,
        place: Option<&WslPlace>,
    ) -> Result<(), HandlerError> {
        let distro = place.map(|p| p.distro.as_str().to_owned());
        let pending = self
            .reads
            .read(ReadLength::Short, move |connection| {
                let mut read = connection.prepare_cached(
                    "SELECT id, operation, committed FROM skill_writes WHERE place IS ?1",
                )?;
                let rows = read
                    .query_map([distro], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            text_column(row, 1, |text| serde_json::from_str::<Journal>(&text))?,
                            row.get::<_, bool>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(rows)
            })
            .await
            .map_err(internal)?;
        for (id, journal, committed) in pending {
            self.finish(place, id, journal, committed).await?;
        }
        Ok(())
    }

    /// Commits the record with its file disposition, so a restart knows which names to keep.
    pub(super) async fn apply(&self, plan: Apply) -> Result<(), HandlerError> {
        let place = plan.record.place.clone();
        let id = plan.id.clone();
        let journal = plan.journal.clone();
        let data = serde_json::to_string(&journal).map_err(internal)?;
        self.writer
            .write(vec![statement(
                "INSERT INTO skill_writes(id,operation,place) VALUES (?,?,?)",
                vec![
                    id.clone().into(),
                    data.into(),
                    place.as_ref().map(|p| p.distro.as_str().to_owned()).into(),
                ],
            )])
            .await
            .map_err(internal)?;
        let result = async {
            let record = wsl::execute(&self.spawner, place.as_ref(), vec![], plan).await?;
            let commit = statement(
                "UPDATE skill_writes SET committed=1 WHERE id=?",
                vec![id.clone().into()],
            );
            self.writer
                .write(vec![record.save(), commit])
                .await
                .map_err(internal)?;
            Ok::<_, HandlerError>(())
        }
        .await;
        let complete = self
            .finish(place.as_ref(), id, journal, result.is_ok())
            .await;
        match (result, complete) {
            (Err(error), Err(cleanup)) => Err(internal(format!(
                "{error}. Could not undo the file changes. {cleanup}"
            ))),
            (result, complete) => result.and(complete),
        }
    }

    async fn finish(
        &self,
        place: Option<&WslPlace>,
        id: String,
        journal: Journal,
        committed: bool,
    ) -> Result<(), HandlerError> {
        wsl::execute(&self.spawner, place, vec![], Finish { journal, committed }).await?;
        self.writer
            .write(vec![statement(
                "DELETE FROM skill_writes WHERE id=?",
                vec![id.into()],
            )])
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
        let mut missing = Vec::new();
        if let Some(folder) = &original {
            for path in changes
                .iter()
                .filter_map(|change| change.destination.as_deref())
            {
                let target = folder.join(path);
                for parent in target
                    .ancestors()
                    .skip(1)
                    .take_while(|path| *path != folder)
                {
                    if parent.try_exists().map_err(internal)? {
                        break;
                    }
                    missing.push(parent.to_owned());
                }
            }
            missing.sort();
            missing.dedup();
            missing.reverse();
        }
        let journal = Journal {
            temporary,
            original,
            target: record.folder.clone(),
            missing,
            steps: changes
                .iter()
                .map(|change| Step {
                    from: change.source.clone(),
                    to: change.destination.clone(),
                    written: change.text.is_some(),
                })
                .collect(),
        };
        Ok(Self {
            id,
            journal,
            record,
            before,
            changes,
        })
    }
}

impl Work for Apply {
    const KIND: wsl::Kind = wsl::Kind::Apply;
    type Output = Record;

    async fn run(self, _: Descriptors) -> Result<Record, HandlerError> {
        let Self {
            journal: work,
            mut record,
            before,
            changes,
            ..
        } = self;
        tokio::task::spawn_blocking(move || {
            work.prepare(changes, before.as_ref())?;
            if let Some(hash) = record.last_update.take() {
                let (_, revision) = inventory(&record)?;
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

    fn prepare(&self, changes: Vec<Change>, before: Option<&Original>) -> Result<(), HandlerError> {
        ensure_contained(&self.temporary).map_err(internal)?;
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
                return Err(internal("The skill root is not available"));
            }
            fs::create_dir_all(root).map_err(internal)?;
        }
        create_new_private_folder(&self.temporary).map_err(internal)?;
        let new = self.temporary.join(NEW);
        if self.original.is_none() {
            fs::create_dir(&new).map_err(internal)?;
        }
        for (index, change) in changes.into_iter().enumerate() {
            let Some(text) = change.text else { continue };
            let path = if self.original.is_some() {
                self.staged(index)
            } else {
                let path = new.join(change.destination.expect("a write has a destination"));
                fs::create_dir_all(path.parent().expect("a staged file has a parent"))
                    .map_err(internal)?;
                path
            };
            let mode = match self.original.as_ref().zip(change.source) {
                Some((from, source)) => file_mode(&from.join(source)).map_err(internal)? & 0o777,
                None => 0o644,
            };
            let mut output = create_new_file(&path, mode).map_err(internal)?;
            output.write_all(text.as_bytes()).map_err(internal)?;
            if let Some(offset) = change.keep_body_at {
                let mut input =
                    checked_file(self.original.as_ref().expect("an existing entry"), ENTRY)?;
                input.seek(io::SeekFrom::Start(offset)).map_err(internal)?;
                io::copy(&mut input, &mut output).map_err(internal)?;
            }
            flush_open_file(&output).map_err(internal)?;
        }
        if let Some(before) = before {
            // A copy of a large body can take time. Check again before moving any original.
            if inventory(&before.record)?.1 != before.revision {
                return Err(write_refused(SkillWriteRefusedReason::FolderChanged));
            }
            self.replace(&before.record.folder).map_err(internal)?;
        } else {
            flush_folder(&new).map_err(internal)?;
        }
        flush_folder(&self.temporary).map_err(internal)?;
        flush_folder(root).map_err(internal)
    }

    fn replace(&self, folder: &Path) -> io::Result<()> {
        fs::create_dir(self.temporary.join(READY))?;
        flush_folder(&self.temporary)?;
        for (index, step) in self.steps.iter().enumerate() {
            if let Some(path) = &step.from {
                let from = folder.join(path);
                ensure_contained(&from)?;
                fs::rename(from, self.backup(index))?;
            }
        }
        flush_folder(&self.temporary)?;
        for (index, step) in self.steps.iter().enumerate() {
            if let Some(path) = &step.to {
                let to = folder.join(path);
                ensure_contained(&to)?;
                let parent = to.parent().expect("a skill file has a parent");
                fs::create_dir_all(parent)?;
                let from = if step.written {
                    self.staged(index)
                } else {
                    self.backup(index)
                };
                move_to_free(&from, &to)?;
                flush_folder(parent)?;
            }
        }
        flush_folder(folder)?;
        if self.target != folder {
            move_to_free(folder, &self.target)?;
        }
        Ok(())
    }

    fn finish(&self, committed: bool) -> io::Result<()> {
        ensure_contained(&self.temporary)?;
        if !self.temporary.try_exists()? {
            return Ok(());
        }
        if let Some(folder) = &self.original {
            if !committed && self.temporary.join(READY).try_exists()? {
                self.rollback(folder)?;
            }
        } else if committed {
            let new = self.temporary.join(NEW);
            if new.try_exists()? {
                ensure_contained(&new)?;
                move_to_free(&new, &self.target)?;
            }
            flush_folder(self.target.parent().expect("a skill has a root"))?;
        }
        remove_tree(&self.temporary)
    }

    fn rollback(&self, folder: &Path) -> io::Result<()> {
        ensure_contained(folder)?;
        if folder != self.target && !folder.try_exists()? {
            ensure_contained(&self.target)?;
            move_to_free(&self.target, folder)?;
        }
        for (index, step) in self.steps.iter().enumerate().rev() {
            let backup = self.backup(index);
            let from = step.from.as_ref().map(|path| folder.join(path));
            let to = step.to.as_ref().map(|path| folder.join(path));
            if let Some(destination) = &to {
                ensure_contained(destination)?;
                if destination.try_exists()? && !self.staged(index).try_exists()? {
                    if step.written {
                        // A retry after the original was restored must leave it untouched.
                        if from.as_ref() != Some(destination) || backup.try_exists()? {
                            fs::rename(destination, self.staged(index))?;
                        }
                    } else if !backup.try_exists()?
                        && from.as_ref().is_some_and(|path| !path.exists())
                    {
                        fs::rename(destination, &backup)?;
                    }
                }
            }
            if let Some(source) = from
                && backup.try_exists()?
            {
                ensure_contained(&source)?;
                move_to_free(&backup, &source)?;
            }
        }
        for path in &self.missing {
            ensure_contained(path)?;
            match fs::remove_dir(path) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        flush_folder(folder)
    }
}

fn move_to_free(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            to.display().to_string(),
        )),
    }
}

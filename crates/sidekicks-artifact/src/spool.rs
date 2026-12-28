//! The creating handle stays with the writer. Keep an independent read handle and
//! a claim on its name through validation, publication and the last preview read.
//! Only abandoned names are eligible for the age-based sweep.

use std::fs::File;
use std::io::{self, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::SystemTime;

use sidekicks_contracts::wire::id::{UuidTextForm, mint_uuid_v7};
use sidekicks_platforms::{HeldFolder, HeldTemporary, StageSelection, open_file_identity};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::missing_entry::MissingEntry as _;
#[cfg(any(test, feature = "test-support"))]
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::removal::StoredTree;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::admission::UploadAdmission;
use crate::payload_store::{ContentHash, OBJECTS, changed_payload, copy_checked};
use crate::refusals::ArtifactError;

/// A single-name spool, held from creation through handoff or verified removal.
pub(crate) struct Spool {
    folder: StoredTree,
    path: PathBuf,
    cleanup: AtomicBool,
    selected: Option<Selection>,
    // Temporary uploads belong to their chooser or peer folder instead.
    work: Option<TaskTrackerToken>,
}

/// Reserve a writer before it can queue on the blocking pool. The token
/// follows a successful open through the last reader and removal.
pub(crate) struct SpoolWrite {
    folder: StoredTree,
    work: TaskTrackerToken,
}

// Move both the file and its claim to the last cleanup, including on cancellation.
struct Selection {
    original: File,
    claim: KeyHold<'static, PathBuf>,
}

impl UploadAdmission {
    /// Join the daemon's spool drain before testing whether it has begun.
    /// Refuse late writers even if the drain already reached zero.
    pub(crate) fn begin_spool(&self) -> io::Result<SpoolWrite> {
        let work = self.spool_work.token();
        if self.spool_work.is_closed() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(SpoolWrite {
            folder: self.spool.clone(),
            work,
        })
    }

    /// Create the writer and its reader together on the blocking pool.
    pub(crate) async fn open_spool(&self) -> io::Result<(Arc<Spool>, File)> {
        let write = self.begin_spool()?;
        tokio::task::spawn_blocking(move || Spool::create(write))
            .await
            .map_err(io::Error::other)?
    }
}

impl Spool {
    /// A chooser or peer transfer already owns this private directory and its cleanup.
    pub(crate) fn temporary(folder: StoredTree, name: PathBuf) -> io::Result<(Arc<Self>, File)> {
        Self::create_named(folder, name, None)
    }

    /// One receiver-owned name per digest in a private transfer directory. A restart
    /// can verify a complete copy or overwrite a torn prefix without allocating a second
    /// copy. The operation owns cleanup, including after an interrupted handoff.
    pub(crate) fn prepare_transfer(
        folder: &StoredTree,
        name: PathBuf,
        hash: &ContentHash,
        size: u64,
        input: File,
        canceled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let path = folder.path().join(&name);
        let claim = OBJECTS
            .try_acquire(path.clone())
            .map_err(|_| io::ErrorKind::AlreadyExists)?;
        let parent = folder.held()?;
        let mut file = parent
            .open_log_file(folder.path(), &name, true)?
            .ok_or(io::ErrorKind::NotFound)?;
        let length = file.metadata()?.len();
        if length > size {
            return Err(changed_payload());
        }
        if length < size || !hash.matches_file(file.try_clone()?, size, &canceled)? {
            // Never repair an I/O failure, cancellation, or a displaced name.
            folder.verify()?;
            parent.verify_log_file(folder.path(), &name, &file)?;
            file.rewind()?;
            copy_checked(input, hash, size, &mut file, &canceled)?;
        }
        file.sync_all()?;
        parent.verify_log_file(folder.path(), &name, &file)?;
        let (original, facts) = parent
            .open_isolated_file(folder.path(), &name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if open_file_identity(&file)? != facts.identity {
            return Err(changed_payload());
        }
        let original = hash.verified(original, size, canceled)?;
        folder.flush_ancestry()?;
        Ok(Self {
            folder: folder.clone(),
            path,
            cleanup: AtomicBool::new(false),
            selected: Some(Selection { original, claim }),
            work: None,
        })
    }

    /// Create an exclusive child. Unlock only after the independent reader selects
    /// the very same file. Close the writer before rename or removal on Windows.
    pub(crate) fn create(write: SpoolWrite) -> io::Result<(Arc<Self>, File)> {
        Self::create_named(
            write.folder,
            PathBuf::from(mint_uuid_v7().to_string()),
            Some(write.work),
        )
    }

    fn create_named(
        folder: StoredTree,
        name: PathBuf,
        work: Option<TaskTrackerToken>,
    ) -> io::Result<(Arc<Self>, File)> {
        let path = folder.path().join(&name);
        let claim = OBJECTS
            .try_acquire(path.clone())
            .map_err(|_| io::ErrorKind::AlreadyExists)?;
        let parent = folder.held()?;
        let stage = HeldTemporary::create_private(parent, folder.path(), || name.clone())
            .map_err(io::Error::other)?;
        let (original, facts) = parent
            .open_isolated_file(folder.path(), &name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if open_file_identity(stage.file())? != facts.identity || facts.size != 0 {
            return Err(changed_payload());
        }
        let writer = stage.file().try_clone()?;
        folder.verify()?;
        stage.keep();
        Ok((
            Arc::new(Self {
                folder,
                path,
                cleanup: AtomicBool::new(work.is_some()),
                selected: Some(Selection { original, claim }),
                work,
            }),
            writer,
        ))
    }

    /// The exclusive name reserved for this spool.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn name(&self) -> &Path {
        Path::new(self.path.file_name().expect("a spool is a child entry"))
    }

    /// The wire ingest identifier minted with the file.
    pub(crate) fn id(&self) -> &str {
        self.name().to_str().expect("a minted spool name is text")
    }

    /// Reopen a reader at byte zero, refusing a replaced, linked or resized spool.
    pub(crate) fn read(&self, size: u64) -> io::Result<File> {
        let (file, facts) = self
            .folder
            .held()?
            .open_isolated_file(self.folder.path(), self.name())?
            .ok_or(io::ErrorKind::NotFound)?;
        let selected = self
            .selected
            .as_ref()
            .expect("a live spool owns its selection");
        if facts.identity != open_file_identity(&selected.original)? || size != facts.size {
            return Err(changed_payload());
        }
        Ok(file)
    }

    /// The same selection for a streaming reader.
    pub(crate) async fn reader(self: &Arc<Self>, size: u64) -> io::Result<tokio::fs::File> {
        let spool = Arc::clone(self);
        let file = tokio::task::spawn_blocking(move || spool.read(size))
            .await
            .map_err(io::Error::other)??;
        Ok(tokio::fs::File::from_std(file))
    }

    /// Keep the writer and its deletion together on the copying task.
    pub(crate) fn copy<T>(
        target: SpoolWrite,
        write: impl FnOnce(&mut File) -> io::Result<T>,
    ) -> io::Result<(Arc<Self>, T)> {
        let (spool, mut file) = Self::create(target)?;
        let result = write(&mut file);
        drop(file);
        match result {
            Ok(value) => Ok((spool, value)),
            Err(failure) => match spool.remove_last() {
                Ok(()) => Err(failure),
                Err(error) => Err(io::Error::other(sidekicks_platforms::AtomicWriteError {
                    failure,
                    removal_failure: Some(error),
                })),
            },
        }
    }

    /// The store or a temporary selection now owns the file.
    pub(crate) fn keep(&self) {
        self.cleanup.store(false, Ordering::Relaxed);
    }

    fn retirement(&mut self) -> Option<impl FnOnce() -> io::Result<()> + Send + 'static + use<>> {
        if !*self.cleanup.get_mut() {
            return None;
        }
        let selected = self.selected.take()?;
        let folder = self.folder.clone();
        let name = self.name().to_owned();
        Some(move || {
            let _claim = selected.claim;
            folder
                .held()?
                .remove_regular_file_while(folder.path(), &name, &selected.original, || {
                    folder.verify()?;
                    if sidekicks_platforms::file_facts_of(&selected.original)?.link_count != 1 {
                        return Err(changed_payload());
                    }
                    Ok(true)
                })
                .none_if_missing()?;
            Ok(())
        })
    }

    /// A dropped blocking writer may still own a copy. The last holder then cleans up.
    pub(crate) fn remove_last(self: Arc<Self>) -> io::Result<()> {
        if let Some(mut spool) = Arc::into_inner(self)
            && let Some(remove) = spool.retirement()
        {
            remove()?;
        }
        Ok(())
    }

    /// Unlink the last holder’s verified file on the blocking pool. Report
    /// any storage or task failure to the abandoning operation.
    pub(crate) async fn discard(self: Arc<Self>) -> io::Result<()> {
        tokio::task::spawn_blocking(move || self.remove_last())
            .await
            .map_err(io::Error::other)?
    }

    /// Preserve the original error and any cleanup error together.
    pub(crate) async fn failed(self: Arc<Self>, failure: ArtifactError) -> ArtifactError {
        let failures = self.discard().await.err().into_iter().collect();
        failure.with_cleanup_failures(failures, "removing the artifact spool")
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let Some(remove) = self.retirement() else {
            return;
        };
        let retire = move || {
            if let Err(error) = remove() {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "failed to clean up an abandoned artifact spool"
                );
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let work = self.work.as_ref().expect("only managed spools retire");
            drop(work.task_tracker().spawn_blocking_on(retire, &runtime));
        } else {
            retire();
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl crate::payload_store::PayloadStore {
    /// Admit a fixture's existing file using the same identity and size checks as a live spool.
    pub async fn admit_test_file<T>(
        &self,
        path: PathBuf,
        hash: &crate::payload_store::ContentHash,
        record: impl Future<Output = Result<T, ArtifactError>>,
    ) -> Result<T, ArtifactError> {
        let invalid_path = || io::Error::from(io::ErrorKind::InvalidInput);
        let parent = path.parent().ok_or_else(invalid_path)?;
        let folder =
            RemovalRoot::open(parent.parent().ok_or_else(invalid_path)?)?.select(parent)?;
        let claim = OBJECTS
            .try_acquire(path.clone())
            .map_err(|_wait| io::Error::from(io::ErrorKind::AlreadyExists))?;
        let (original, facts) = folder
            .held()?
            .open_isolated_file(
                parent,
                Path::new(path.file_name().ok_or_else(invalid_path)?),
            )?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let spool = Arc::new(Spool {
            folder,
            path,
            cleanup: AtomicBool::new(true),
            selected: Some(Selection { original, claim }),
            work: Some(tokio_util::task::TaskTracker::new().token()),
        });
        self.admit(spool, hash, facts.size, record).await
    }
}

/// Count each listed spool and record every failure. Never wait for an active
/// writer, reader or publication and never follow a stale directory entry.
pub(crate) fn reap(folder: &StoredTree, before: SystemTime) -> (u64, Vec<io::Error>) {
    let entries = folder
        .verify()
        .and_then(|()| HeldFolder::open_stored(folder.path(), folder.path()))
        .and_then(HeldFolder::entry_names);
    let entries = match entries {
        Ok(entries) => entries,
        Err(error) => return (0, vec![error]),
    };
    let mut examined = 0;
    let mut failures = Vec::new();
    for entry in entries {
        examined += 1;
        let removal = entry.and_then(|name| {
            let Some(text) = name.to_str() else {
                return Ok(());
            };
            // A crash after the private rename leaves a locked retirement's
            // payload instead of the UUID. Only that exact idle claim can go.
            let stages = StageSelection::Retirements;
            if stages.recognizes(text) {
                let parent = folder.held()?;
                let name = Path::new(&name);
                if let Some((identity, time)) =
                    parent.open_copy_stage(folder.path(), name, stages)?
                    && time < before
                {
                    parent.remove_idle_stage(folder.path(), name, stages, |entry, changed| {
                        folder.verify()?;
                        Ok(entry == identity && changed == time)
                    })?;
                }
                return Ok(());
            }
            if !UuidTextForm::new(text)
                .is_ok_and(|id| id.version() == 7 && id.text().as_str() == text)
            {
                return Ok(());
            }
            let Ok(_claim) = OBJECTS.try_acquire(folder.path().join(&name)) else {
                return Ok(());
            };
            let parent = folder.held()?;
            let name = Path::new(&name);
            let Some((file, _)) = parent.open_isolated_file(folder.path(), name)? else {
                return Ok(());
            };
            if file.metadata()?.modified()? < before {
                parent.remove_regular_file_while(folder.path(), name, &file, || {
                    folder.verify()?;
                    Ok(sidekicks_platforms::file_facts_of(&file)?.link_count == 1
                        && file.metadata()?.modified()? < before)
                })?;
            }
            Ok(())
        });
        if let Err(error) = removal.none_if_missing() {
            failures.push(error);
        }
    }
    (examined, failures)
}

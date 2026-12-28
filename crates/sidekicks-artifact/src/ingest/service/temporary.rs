//! An upload without a session lives only inside its owner's short-lived selection folder.
//! It shares the upload ledger, spool writer, ordering and replay checks. There is no manifest.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::Digest as _;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::ingest::{
    ArtifactIngestStartResponse, ArtifactIngestWriteRequest, ArtifactIngestWriteResponse,
};
use sidekicks_contracts::artifacts::operations::IngestStreamInvalidReason;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_platforms::{
    EntryIdentity, FileFacts, HeldFolder, file_facts_of, open_file_identity,
};
use sidekicks_provider::driver::attachments::ResolvedAttachment;
use sidekicks_store::data_folder::removal::{RemovalRoot, RunFolderIdentity, StoredTree};

use super::{MAX_INGEST_STREAM_LIFETIME, StreamProgress, ingest_id_text, write_chunk};
use crate::id::mint_artifact_id;
use crate::payload_store::{ContentHash, OBJECTS, PayloadStore, changed_payload};
use crate::refusals::{ingest_start_idempotency_conflict, ingest_stream_invalid};
use crate::spool::Spool;
use crate::validation::ArtifactPipeline;

pub use crate::refusals::ArtifactError;

struct File {
    name: String,
    declared: u64,
    entry: EntryIdentity,
    opened: Instant,
    state: State,
}

enum State {
    Writing(Box<StreamProgress>, Directory),
    Dropped,
    Complete(ArtifactId, SelectedAttachment),
}

enum Directory {
    Batch,
    Child(StoredTree),
    Spool(StoredTree),
}

/// Where to publish a temporary selection inside its owner's private folder.
#[derive(Clone, Copy)]
pub enum TemporaryName {
    /// The opaque stream id, independent of the chooser's display name.
    Stream,
    /// A managed spool until the outbox accepts the verified snapshot.
    Snapshot,
    /// Preserve a received basename, including duplicates, in its own child.
    NamedChild,
}

/// The owner supplies a private temporary folder, releases it on cancellation or handoff
/// and confines all access to the requester that holds this set.
pub struct TemporaryUploads {
    folder: StoredTree,
    files: HashMap<String, File>,
    starts: HashMap<ClientUuid, String>,
    completed: HashMap<ArtifactId, String>,
}

impl TemporaryUploads {
    /// Owner deadline for abandoning a stalled selection.
    pub const LIFETIME: Duration = MAX_INGEST_STREAM_LIFETIME;

    /// Bind a private folder to its creator's open handle. Blocks on disk and
    /// fails on a missing or substituted folder.
    pub fn new(path: &Path, held: &HeldFolder) -> io::Result<Self> {
        let root = RemovalRoot::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let folder = root.select(path)?;
        if folder.held()?.identity()? != held.identity()? {
            return Err(changed_payload());
        }
        Self::from_tree(folder)
    }

    /// Start a batch under an existing selection, retaining its complete ancestry.
    pub fn from_tree(folder: StoredTree) -> io::Result<Self> {
        folder.held()?;
        Ok(Self {
            folder,
            files: HashMap::new(),
            starts: HashMap::new(),
            completed: HashMap::new(),
        })
    }

    /// Open or replay the same selection. Leave the requested reserve free on the volume.
    /// A peer snapshot reserves its verified single leaf immediately. A browser
    /// selection uses its opaque stream id and never supplies a filesystem name.
    pub async fn start(
        &mut self,
        pipeline: &ArtifactPipeline,
        destination: TemporaryName,
        key: ClientUuid,
        name: &str,
        declared: u64,
        reserve: u64,
    ) -> Result<ArtifactIngestStartResponse, ArtifactError> {
        if let Some(id) = self.starts.get(&key) {
            let prior = &self.files[id];
            if prior.name != name || prior.declared != declared {
                return Err(ingest_start_idempotency_conflict(id).into());
            }
            return Ok(ArtifactIngestStartResponse {
                ingest_id: ingest_id_text(id),
            });
        }
        // Count the free space floor in this same serialized admission decision.
        let upload = pipeline
            .admission
            .admit(declared.saturating_add(reserve), Some(name))
            .await?;
        upload.set_remaining_bytes(declared);
        let id = mint_uuid_v7().to_string();
        let leaf = if matches!(destination, TemporaryName::NamedChild) {
            name
        } else {
            &id
        };
        if leaf.contains(':') || Path::new(leaf).file_name() != Some(std::ffi::OsStr::new(leaf)) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let leaf = PathBuf::from(leaf);
        let folder = self.folder.clone();
        let child = PathBuf::from(id.as_str());
        let pending = if matches!(destination, TemporaryName::Snapshot) {
            Some((
                pipeline.admission.begin_spool()?,
                pipeline.admission.spool.clone(),
            ))
        } else {
            None
        };
        let (spool, writer, directory, entry) = tokio::task::spawn_blocking(move || {
            let ((spool, writer), directory) = if let Some((pending, spools)) = pending {
                (Spool::create(pending)?, Directory::Spool(spools))
            } else if matches!(destination, TemporaryName::NamedChild) {
                let selected = folder.create_private_child(child.as_os_str())?;
                (
                    Spool::temporary(selected.clone(), &leaf)?,
                    Directory::Child(selected),
                )
            } else {
                (Spool::temporary(folder, &leaf)?, Directory::Batch)
            };
            let entry = open_file_identity(&writer)?;
            Ok::<_, io::Error>((spool, writer, directory, entry))
        })
        .await??;
        self.starts.insert(key, id.clone());
        self.files.insert(
            id.clone(),
            File {
                name: name.to_owned(),
                declared,
                entry,
                opened: Instant::now(),
                state: State::Writing(
                    Box::new(StreamProgress::new(writer, spool, upload)),
                    directory,
                ),
            },
        );
        Ok(ArtifactIngestStartResponse {
            ingest_id: ingest_id_text(&id),
        })
    }

    /// Record the creating handle's identity before accepting bytes into a
    /// durable outbox. Fail if the upload is no longer in progress.
    pub fn writer_identity(&self, id: &str) -> io::Result<EntryIdentity> {
        let Some(File {
            state: State::Writing(..),
            entry,
            ..
        }) = self.files.get(id)
        else {
            return Err(changed_payload());
        };
        Ok(*entry)
    }

    /// Serialize publication and retirement at the durable snapshot name.
    /// The blocking task retains the selection even on cancellation.
    /// Returns the file operation's result or an interrupted task error.
    pub async fn with_snapshot<T: Send + 'static>(
        path: PathBuf,
        operation: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let claim = OBJECTS.acquire(path).await;
        tokio::task::spawn_blocking(move || {
            let _claim = claim;
            operation()
        })
        .await
        .map_err(io::Error::other)?
    }

    /// True for a stream in this one selection, including its completed handles.
    pub fn contains(&self, id: &str) -> bool {
        self.files.contains_key(id)
    }

    /// Return the ordinary stream refusal when there is no matching active selection.
    pub fn unknown(id: &str) -> ArtifactError {
        ingest_stream_invalid(id, IngestStreamInvalidReason::UnknownStream).into()
    }

    fn stream(&mut self, id: &str) -> Result<&mut File, ArtifactError> {
        let file = self.files.get_mut(id).ok_or_else(|| Self::unknown(id))?;
        if file.opened.elapsed() > Self::LIFETIME {
            file.state = State::Dropped;
            return Err(
                ingest_stream_invalid(id, IngestStreamInvalidReason::LifetimeExpired).into(),
            );
        }
        Ok(file)
    }

    /// Append a numbered chunk or replay the last one without appending it again.
    pub async fn write(
        &mut self,
        request: ArtifactIngestWriteRequest,
    ) -> Result<ArtifactIngestWriteResponse, ArtifactError> {
        let id = request.ingest_id.as_str();
        let file = self.stream(id)?;
        if matches!(file.state, State::Complete(..)) {
            return Err(
                ingest_stream_invalid(id, IngestStreamInvalidReason::AlreadyCompleted).into(),
            );
        }
        let State::Writing(progress, directory) =
            std::mem::replace(&mut file.state, State::Dropped)
        else {
            return Err(ArtifactError::StreamWriteDropped);
        };
        let declared = file.declared;
        let sequence = request.sequence_number.get();
        let chunk = request.chunk.into_bytes();
        let (progress, outcome) =
            tokio::task::spawn_blocking(move || write_chunk(*progress, declared, sequence, &chunk))
                .await?;
        let reply = outcome.reply(
            request.ingest_id,
            progress.received_bytes,
            &file.name,
            declared,
        )?;
        progress
            .upload
            .set_remaining_bytes(declared - progress.received_bytes);
        file.state = State::Writing(Box::new(progress), directory);
        Ok(reply)
    }

    /// Close the writer before recording final file facts. A folder selection
    /// retains its shared directory handle without a reader per completed file.
    /// Fail on an incomplete or replaced upload or a failed disk operation.
    pub async fn complete(&mut self, id: &str) -> Result<ArtifactId, ArtifactError> {
        let batch = self.folder.clone();
        let file = self.stream(id)?;
        match &file.state {
            State::Complete(artifact, _) => return Ok(*artifact),
            State::Writing(progress, _) if progress.received_bytes != file.declared => {
                return Err(
                    ingest_stream_invalid(id, IngestStreamInvalidReason::SequenceBroken).into(),
                );
            }
            State::Writing(..) | State::Dropped => {}
        }
        let State::Writing(progress, directory) =
            std::mem::replace(&mut file.state, State::Dropped)
        else {
            return Err(ArtifactError::StreamWriteDropped);
        };
        let size = file.declared;
        let (hash, selected) = tokio::task::spawn_blocking(move || {
            drop(progress.writer);
            let reader = progress.spool.read(size)?;
            let facts = file_facts_of(&reader)?;
            let path = progress.spool.path().to_owned();
            let (folder, child, spool) = match directory {
                Directory::Batch => (batch, None, None),
                Directory::Child(child) => (batch, Some(child.run_identity()?), None),
                Directory::Spool(folder) => (folder, None, Some(progress.spool)),
            };
            folder.verify()?;
            let hash = ContentHash::of_sha256(&progress.content_hash.finalize());
            Ok::<_, io::Error>((
                hash,
                TemporaryFile {
                    folder,
                    child,
                    spool,
                    path,
                    facts,
                },
            ))
        })
        .await??;
        let artifact = mint_artifact_id();
        file.state = State::Complete(
            artifact,
            SelectedAttachment {
                source: Source::Temporary(Arc::new(selected)),
                name: file.name.clone(),
                size,
                hash,
            },
        );
        self.completed.insert(artifact, id.to_owned());
        Ok(artifact)
    }

    /// Only an already completed local reference can answer this selection.
    pub fn file(&self, id: ArtifactId) -> Option<SelectedAttachment> {
        let file = self.files.get(self.completed.get(&id)?)?;
        match &file.state {
            State::Complete(done, selected) if *done == id => Some(selected.clone()),
            State::Writing(..) | State::Dropped | State::Complete(..) => None,
        }
    }
}

/// One authorized file and its expected contents. Spools retain the original
/// identity, while stored objects are bound to the resolver's manifest digest.
#[derive(Clone)]
pub struct SelectedAttachment {
    source: Source,
    name: String,
    size: u64,
    hash: ContentHash,
}

#[derive(Clone)]
enum Source {
    Temporary(Arc<TemporaryFile>),
    Stored(Arc<PayloadStore>),
}

struct TemporaryFile {
    folder: StoredTree,
    child: Option<RunFolderIdentity>,
    spool: Option<Arc<Spool>>,
    path: PathBuf,
    facts: FileFacts,
}

impl TemporaryFile {
    // A completed batch shares just its root handles. Reopen a named child's
    // exact generation for the duration of a read or a flush.
    fn directory(&self) -> io::Result<StoredTree> {
        let Some(identity) = &self.child else {
            return Ok(self.folder.clone());
        };
        let path = self.path.parent().ok_or_else(changed_payload)?;
        let child = self.folder.descendant(path)?;
        child.require_recorded_tree(identity)?;
        Ok(child)
    }
}

impl ArtifactPipeline {
    /// Bind a session resolver result to this store. Reject a different store or
    /// a path that cannot name the originally resolved digest.
    pub fn select_attachment(&self, file: ResolvedAttachment) -> io::Result<SelectedAttachment> {
        Ok(SelectedAttachment {
            hash: self.payloads.object_hash(&file.path)?,
            size: file.size_bytes.get(),
            name: file.file_name.into_string(),
            source: Source::Stored(Arc::clone(&self.payloads)),
        })
    }
}

impl SelectedAttachment {
    /// Original display name. Never use this as a trusted path.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Location inside the selected store or private upload directory.
    pub fn path(&self) -> PathBuf {
        match &self.source {
            Source::Temporary(file) => file.path.clone(),
            Source::Stored(store) => store.object_path_of(&self.hash),
        }
    }

    /// Content approved by the sender or manifest.
    pub fn hash(&self) -> &ContentHash {
        &self.hash
    }

    /// Expected size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Move a completed managed spool to its journaled outbox slot. Refuse a
    /// changed selection or occupied slot. Flush both sides of the rename.
    pub fn publish_snapshot(&self, tree: &StoredTree, key: &ClientUuid) -> io::Result<FileFacts> {
        let Source::Temporary(selected) = &self.source else {
            return Err(changed_payload());
        };
        let spool = selected.spool.as_ref().ok_or_else(changed_payload)?;
        let source = &selected.folder;
        let name = selected.path.file_name().ok_or_else(changed_payload)?;
        let target = Path::new(key.as_str());
        let input = self.open()?;
        source.held()?.move_regular_file_while(
            source.path(),
            Path::new(name),
            &input,
            tree.held()?,
            &tree.path().join(target),
            || {
                tree.verify()?;
                self.open()?;
                Ok(())
            },
        )?;
        spool.keep();
        tree.held()?
            .flush_regular_file(tree.path(), target, selected.facts.identity)?;
        tree.flush_ancestry()?;
        source.flush_ancestry()?;
        let (_, published) = tree
            .held()?
            .open_isolated_file(tree.path(), target)?
            .ok_or_else(changed_payload)?;
        if published
            != (FileFacts {
                changed: published.changed,
                ..selected.facts
            })
        {
            return Err(changed_payload());
        }
        Ok(published)
    }

    /// Flush the exact verified file, its own directory and each directory
    /// naming it. A named child must match the one selected by the writer.
    pub fn flush_temporary(&self, verified: &std::fs::File) -> io::Result<()> {
        let Source::Temporary(selected) = &self.source else {
            return Err(changed_payload());
        };
        let folder = selected.directory()?;
        let name = selected.path.file_name().ok_or_else(changed_payload)?;
        if file_facts_of(verified)? != selected.facts {
            return Err(changed_payload());
        }
        folder.held()?.flush_regular_file(
            folder.path(),
            Path::new(name),
            selected.facts.identity,
        )?;
        folder.flush_ancestry()?;
        self.open()?;
        Ok(())
    }

    /// Open the isolated source for a copy that checks the resulting digest.
    /// Blocks on disk and fails if the original selection cannot be established.
    pub fn open(&self) -> io::Result<std::fs::File> {
        match &self.source {
            Source::Temporary(selected) => {
                let name = selected.path.file_name().ok_or_else(changed_payload)?;
                let folder = selected.directory()?;
                let parent = folder.path();
                let held = folder.held()?;
                let (file, facts) = held
                    .open_isolated_file(parent, Path::new(name))?
                    .ok_or_else(changed_payload)?;
                folder.verify()?;
                if facts != selected.facts || facts.size != self.size {
                    return Err(changed_payload());
                }
                Ok(file)
            }
            Source::Stored(store) => store.open(&self.hash, Some(self.size)),
        }
    }
}

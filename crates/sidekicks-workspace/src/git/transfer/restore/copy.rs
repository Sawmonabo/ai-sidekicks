//! A single active copy per operation. Persist ownership before the first
//! byte and keep it until publication and removal of the stage are durable.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, HeldTemporary, entry_identity,
    file_facts_of, file_mode_of, is_regular_write_stage,
};
use sidekicks_std::file::clone_or_copy::CopyRoot;
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{
    BeforeImage, BeforeImages, ConditionalWrite, GIT_OUTPUT_MAX_BYTES, GitObjectId, GitRunner,
    INDEX_FILE_NAME, InstallationFiles, RegisteredWorktree, Sha256Hex, TransferError,
    WorkspacePayload, files, journal, write_record,
};

const MARKER: &str = "workspace-copy";

#[derive(Serialize, Deserialize)]
pub(super) enum Source {
    Body(Sha256Hex),
    Blob(GitObjectId),
    Index(PathBuf, FileFacts),
}

#[derive(Serialize, Deserialize)]
struct Pending {
    source: Source,
    parent: DirectoryIdentity,
    name: String,
    directory: Option<DirectoryIdentity>,
    file: FileIdentity,
    initial_mode: u32,
    final_mode: u32,
}

/// The original staged file across a rename. Its number alone may have
/// been reused by the time the receiving process reopens the destination.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct FileIdentity {
    entry: EntryIdentity,
    created: SystemTime,
}

impl FileIdentity {
    pub(super) fn matches(self, file: &File, facts: FileFacts) -> io::Result<bool> {
        Ok(facts.identity == self.entry && creation_time(file)? == Some(self.created))
    }
}

fn creation_time(file: &File) -> io::Result<Option<SystemTime>> {
    match file.metadata()?.created() {
        Ok(time) => Ok(Some(time)),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) struct Destination<'a> {
    pub(super) staging: &'a Path,
    pub(super) folder: &'a HeldFolder,
    pub(super) path: &'a Path,
    pub(super) mode: u32,
}

impl Destination<'_> {
    pub(super) fn publish(
        self,
        payload: &WorkspacePayload,
        source: Source,
        fill: impl FnOnce(&mut &File, FileIdentity) -> io::Result<()>,
        check: impl FnOnce() -> io::Result<()>,
    ) -> Result<(FileFacts, FileIdentity), TransferError> {
        payload.check()?;
        let local = payload.path().parent().ok_or(TransferError::Invalid)?;
        let marker = local.join(MARKER);
        let parent = HeldFolder::open(self.staging)?;
        let identity = DirectoryIdentity::read(self.staging)?;
        if identity.is_ambiguous() {
            return Err(TransferError::Unsupported);
        }
        parent.require_identity(self.staging, identity)?;
        self.folder
            .require_retirement_access(self.path.parent().ok_or(TransferError::Invalid)?)?;
        let mut copy = HeldTemporary::create_private_copy(&parent, self.staging)?;
        let (entry, directory) = copy.copy_entry()?;
        // Refuse while the locked empty reservation still has automatic cleanup.
        // After the first write even cancellation needs restart-safe evidence.
        if directory.is_some_and(DirectoryIdentity::is_ambiguous) {
            return Err(TransferError::Unsupported);
        }
        let pending = Pending {
            source,
            parent: identity,
            name: entry
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(TransferError::Invalid)?
                .to_owned(),
            directory,
            file: FileIdentity {
                entry: file_facts_of(copy.file())?.identity,
                created: creation_time(copy.file())?.ok_or(TransferError::Unsupported)?,
            },
            initial_mode: file_mode_of(copy.file())?,
            final_mode: self.mode,
        };
        parent.require_identity(self.staging, pending.parent)?;
        parent.flush(self.staging)?;
        let proof = write_record(
            payload,
            &marker,
            &HeldFolder::open(local)?,
            &pending,
            ConditionalWrite::Create(0o600),
        )?;
        fill(&mut copy.begin_copy()?, pending.file)?;
        payload.check()?;
        copy.finish_copy(self.mode, None)?;
        let saved = copy.move_copy_while(&parent, self.folder, self.path, || {
            self.folder.require_retirement_access(
                self.path.parent().ok_or(io::ErrorKind::InvalidInput)?,
            )?;
            check()
        })?;
        payload.check()?;
        journal::remove_local(&CopyRoot::open(local)?, &marker, proof)?;
        Ok((saved, pending.file))
    }
}

/// Recover from either side of the move. The normal file journal or index
/// receipt checks a published file. Here only the external stage is retired.
pub(super) async fn recover(
    git: &GitRunner,
    installation: &InstallationFiles,
    checkout: Option<&RegisteredWorktree>,
) -> Result<(), TransferError> {
    let payload = installation.payload.clone();
    let local = payload
        .path()
        .parent()
        .ok_or(TransferError::Invalid)?
        .to_owned();
    let Some((file, facts)) = files::open(&local, Path::new(MARKER))? else {
        return Ok(());
    };
    if facts.size > GIT_OUTPUT_MAX_BYTES as u64 {
        return Err(TransferError::Invalid);
    }
    let pending: Pending = serde_json::from_reader(io::BufReader::new(file.take(facts.size)))?;
    let staging = match &pending.source {
        Source::Index(..) => checkout.ok_or(TransferError::Invalid)?.common.clone(),
        Source::Body(_) | Source::Blob(_) => installation
            .target
            .parent()
            .ok_or(TransferError::Invalid)?
            .to_owned(),
    };
    let blob = if let Source::Blob(id) = &pending.source {
        let mut images =
            BeforeImages::in_checkout(git, None, &installation.target, vec![id.clone()])
                .await
                .map_err(io::Error::other)?;
        let Some((_, BeforeImage::Read(bytes))) = images
            .next_batch()
            .await
            .map_err(io::Error::other)?
            .and_then(|mut batch| batch.pop())
        else {
            return Err(TransferError::Conflict);
        };
        Some(bytes)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        payload.check()?;
        pending.retire(&payload, &staging, blob.as_deref())?;
        payload.check()?;
        journal::remove_local(&CopyRoot::open(&local)?, &local.join(MARKER), facts)?;
        Ok(())
    })
    .await?
}

impl Pending {
    fn retire(
        &self,
        payload: &WorkspacePayload,
        staging: &Path,
        blob: Option<&[u8]>,
    ) -> io::Result<()> {
        if !is_regular_write_stage(&self.name) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let parent = HeldFolder::open(staging)?;
        parent.require_identity(staging, self.parent)?;
        let name = Path::new(&self.name);
        let Some(entry) = entry_identity(&staging.join(name)).none_if_missing()? else {
            return parent.flush(staging);
        };
        if self.parent.is_ambiguous()
            || entry.identity
                != self
                    .directory
                    .map_or(self.file.entry, |stage| stage.identity)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        parent.retire_copy_while(staging, name, self.directory, |file, facts| {
            if !self.file.matches(file, facts)?
                || ![self.initial_mode, self.final_mode].contains(&file_mode_of(file)?)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let prefix = |reader: &mut dyn io::Read| -> io::Result<_> {
                let mut input = files::CheckedReader(reader, &payload.cancel).take(facts.size);
                let digest = copy_with_sha256(&mut input, &mut io::sink(), |_| {})?;
                if input.limit() != 0 {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(digest)
            };
            let expected = match &self.source {
                Source::Blob(_) => prefix(&mut blob.ok_or(io::ErrorKind::InvalidData)?)?,
                Source::Body(_) | Source::Index(..) => {
                    let (mut source, original) = self.original(payload)?;
                    let digest = prefix(&mut source)?;
                    if file_facts_of(&source)? != original {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    digest
                }
            };
            let mut staged = file;
            if prefix(&mut staged)? != expected || file_facts_of(file)? != facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
            payload.check()?;
            parent.require_identity(staging, self.parent)
        })
    }

    fn original(&self, payload: &WorkspacePayload) -> io::Result<(File, FileFacts)> {
        match &self.source {
            Source::Body(id) => files::open(payload.path(), Path::new(id.as_str()))?
                .ok_or_else(|| io::ErrorKind::NotFound.into()),
            Source::Index(name, expected) if name.file_name() == Some(name.as_os_str()) => {
                let local = payload.path().parent().ok_or(io::ErrorKind::InvalidInput)?;
                files::open(local, &name.join(INDEX_FILE_NAME))?
                    .filter(|(_, facts)| facts == expected)
                    .ok_or_else(|| io::ErrorKind::InvalidData.into())
            }
            Source::Blob(_) | Source::Index(..) => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

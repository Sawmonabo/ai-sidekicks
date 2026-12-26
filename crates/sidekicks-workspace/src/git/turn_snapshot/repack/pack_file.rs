//! Establish that a pack, its name and its index agree before restoring it or
//! relying on it to replace older packs. Git verifies the pack and index together.

use std::collections::HashSet;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::FileFacts;
use sidekicks_std::scheduler::budget::run_blocking;
use tokio::time::Instant;

use super::storage::{SelectedFile, SweepStorage, require_exact_name};
use super::{
    CapturePacking, FOLD_TIMEOUT, PACK_EXTENSION, PACK_INDEX_EXTENSION, PACK_SEGMENT, PackingError,
};
use crate::git::process::{GIT_OUTPUT_MAX_BYTES, GitCall};
use crate::git::turn_snapshot::capture_folder::in_git_folder;
use crate::git::turn_snapshot::capture_steps::joined;

/// A checked pack and the index describing it. Both handles stay live across Git calls.
pub(super) struct PackFiles {
    pub(super) data: SelectedFile,
    pub(super) index: SelectedFile,
}

impl PackFiles {
    fn open(storage: &SweepStorage, data: &Path, id: &GitObjectId) -> io::Result<Self> {
        storage.verify()?;
        let packs = &storage.packs;
        let index = format!("{PACK_SEGMENT}-{}.{PACK_INDEX_EXTENSION}", id.as_str());
        let mut data = SelectedFile::open(packs, data)?.ok_or(io::ErrorKind::NotFound)?;
        let index = SelectedFile::open(packs, Path::new(&index))?.ok_or(io::ErrorKind::NotFound)?;
        // Git verifies the checksum in the trailer, but the path may have been substituted.
        let mut trailer = vec![0; id.as_str().len() / 2];
        let length = i64::try_from(trailer.len()).map_err(io::Error::other)?;
        data.file.seek(SeekFrom::End(-length))?;
        data.file.read_exact(&mut trailer)?;
        if base16ct::lower::encode_string(&trailer) != id.as_str() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let pair = Self { data, index };
        pair.verify(storage)?;
        Ok(pair)
    }

    /// Check both selected entries under the original store, including their spellings.
    pub(super) fn verify(&self, storage: &SweepStorage) -> io::Result<()> {
        let packs = &storage.packs;
        for file in [&self.data, &self.index] {
            require_exact_name(packs.held()?, packs.path(), file.name.as_os_str())?;
            file.verify(packs)?;
        }
        Ok(())
    }
}

impl CapturePacking {
    /// Validate an exact pair, including a pack still set aside under its temporary name.
    /// Never build a missing index or write a reverse index during verification.
    pub(super) async fn verify_pack(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        name: PathBuf,
        id: GitObjectId,
        started: Instant,
    ) -> Result<PackFiles, PackingError> {
        let selected = Arc::clone(storage);
        let pair = joined(run_blocking(move || PackFiles::open(&selected, &name, &id)).await)
            .map_err(PackingError::Folder)?;
        let mut arguments = in_git_folder(
            storage.folder(),
            &[],
            &["index-pack", "--verify", "--no-rev-index", "-o"],
        );
        arguments.push(storage.packs.path().join(&pair.index.name).into_os_string());
        arguments.push(storage.packs.path().join(&pair.data.name).into_os_string());
        self.git
            .run_within(place, GitCall::read(arguments), remaining(started))
            .await?;
        let selected = Arc::clone(storage);
        joined(
            run_blocking(move || {
                selected.verify()?;
                pair.verify(&selected)?;
                Ok(pair)
            })
            .await,
        )
        .map_err(PackingError::Folder)
    }

    /// Require exactly the objects promised by the local walk, independently of
    /// the old packs that still make those objects visible to Git.
    pub(super) async fn replacement_pack(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        output: &[u8],
        kept: &HashSet<GitObjectId>,
        started: Instant,
    ) -> Result<Option<PackFiles>, PackingError> {
        if kept.is_empty() && output.is_empty() {
            return Ok(None);
        }
        let id = GitObjectId::new(String::from_utf8_lossy(output).trim().to_owned()).ok_or(
            PackingError::UnreadableAnswer {
                command: "pack-objects",
                reason: "expected a single pack id",
            },
        )?;
        let name = format!("{PACK_SEGMENT}-{}.{PACK_EXTENSION}", id.as_str());
        let pair = self
            .verify_pack(place, storage, name.into(), id, started)
            .await?;
        let contents = self
            .read_pack_index(
                place,
                storage,
                pair.index.name.clone(),
                pair.index.facts,
                started,
            )
            .await?;
        if contents != *kept {
            return Err(PackingError::Folder(io::Error::other(
                "the replacement pack has a different object set",
            )));
        }
        Ok(Some(pair))
    }

    /// Read an isolated pack index under the caller's existing deadline and Git output bound.
    pub(super) async fn read_pack_index(
        &self,
        place: Option<&Place>,
        storage: &SweepStorage,
        name: PathBuf,
        facts: FileFacts,
        started: Instant,
    ) -> Result<HashSet<GitObjectId>, PackingError> {
        let packs = storage.packs.clone();
        let bytes = joined(
            run_blocking(move || {
                let index = SelectedFile::require(&packs, &name, facts)?;
                let mut bytes = Vec::new();
                (&index.file)
                    .take(GIT_OUTPUT_MAX_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > GIT_OUTPUT_MAX_BYTES {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                index.verify(&packs)?;
                Ok(bytes)
            })
            .await,
        )
        .map_err(PackingError::Folder)?;
        let arguments = in_git_folder(storage.folder(), &[], &["show-index"]);
        let call = GitCall::read(arguments).with_input(bytes);
        let output = self.git.run_within(place, call, remaining(started)).await?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                line.split(' ')
                    .nth(1)
                    .and_then(|id| GitObjectId::new(id.to_owned()))
                    .ok_or(PackingError::UnreadableAnswer {
                        command: "show-index",
                        reason: "a line does not name an object id second",
                    })
            })
            .collect()
    }
}

/// Share a single fold budget across the calls in a reclaim or recovery.
pub(super) fn remaining(started: Instant) -> std::time::Duration {
    FOLD_TIMEOUT.saturating_sub(started.elapsed())
}

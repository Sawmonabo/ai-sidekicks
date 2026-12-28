//! One side of one admitted Review change. Only the service selects a blob or file.
//! A working picture must still match both the checked file and Git's full blob id.

use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use sidekicks_contracts::artifacts::ingest::ARTIFACT_CHUNK_MAX_BYTES;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{GitObjectId, ReviewFileOffer};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use tokio::io::AsyncWriteExt as _;
use tokio::time::timeout;

use super::{DiffError, Repository, file_entry, gap, working};
use crate::git::diff::catalog::SelectedFile;
use crate::git::diff::working::PlainCapture;
use crate::git::process::{GIT_COMMAND_TIMEOUT, GitError, GitRunner, GitSpool, GitStorage};
use crate::git::turn_snapshot::capture::ObjectFormat;
use crate::wsl::{Request, Work, distribution_place, require_absolute};

/// The selected side, stored under the comparison's existing scratch budget.
pub struct Picture(GitStorage);

impl Picture {
    /// Read the exact original or replacement from the admitted project.
    /// Refuse a missing blob, a replaced entry or an incomplete transfer.
    pub async fn project(
        git: &GitRunner,
        place: Option<&Place>,
        root: &Path,
        plain: Option<(&Path, PlainCapture)>,
        file: &SelectedFile,
        before: bool,
        working_tree: bool,
    ) -> Result<Self, DiffError> {
        let blob = file.file.blob(before).ok_or(DiffError::Incomplete)?;
        let (query, data) = if working_tree && !before {
            let offer = file.offer.clone().ok_or(DiffError::Incomplete)?;
            (
                Query::Working(root.to_owned(), file.file.path().clone(), offer),
                None,
            )
        } else if let Some((data, capture)) = plain {
            (
                Query::Original(root.to_owned(), capture, blob.clone()),
                Some(data),
            )
        } else {
            return read_blob(git, place, Repository::Checkout(root.to_owned()), blob).await;
        };
        let spool = if let Some(distribution) = distribution_place(place) {
            let work = Request(Work::Picture(Box::new(query)));
            let mut stream = wsl::open(git.spawner(), distribution, &work).await?;
            let bound = GIT_COMMAND_TIMEOUT + wsl::CALL_DEADLINE;
            let Ok(received) = timeout(bound, GitSpool::receive(git, &mut stream)).await else {
                return Err(GitError::TimedOut { timeout: bound }.into());
            };
            received?
        } else {
            query.local(git, data).await?
        };
        Self::verified(spool, blob).await
    }

    async fn verified(spool: GitSpool, blob: &GitObjectId) -> Result<Self, DiffError> {
        let stored = spool.finish().await?;
        let actual = if blob.as_str().len() == ObjectFormat::Sha1.object_id_hex_length() {
            digest::<Sha1>(&stored).await?
        } else {
            digest::<Sha256>(&stored).await?
        };
        if actual != blob.as_str() || stored.len() == 0 {
            return Err(DiffError::Incomplete);
        }
        Ok(Self(stored))
    }

    /// Inspect the verified image on a bounded disk worker. The reader holds no
    /// path or editor grant. A stalled read retains its scratch charge.
    pub async fn inspect<T: Send + 'static>(
        &self,
        read: impl FnOnce(PictureReader) -> io::Result<T> + Send + 'static,
    ) -> Result<T, DiffError> {
        let reader = PictureReader {
            stored: self.0.clone(),
            offset: 0,
        };
        Ok(read_within_ceiling(&std::env::temp_dir(), move |_| read(reader)).await?)
    }

    /// Read at most one attachment window and report the full side's length.
    /// A failed read or offset past the last byte invalidates the window.
    pub async fn page(&self, offset: usize) -> Result<(usize, Vec<u8>), DiffError> {
        let size = self.0.len();
        if offset >= size {
            return Err(DiffError::Incomplete);
        }
        Ok((
            size,
            self.0
                .bytes(offset..(offset + PAGE_MAX_BYTES).min(size))
                .await?,
        ))
    }
}

/// A seekable view of one immutable selection for picture metadata readers.
pub struct PictureReader {
    stored: GitStorage,
    offset: u64,
}

impl io::Read for PictureReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let start = usize::try_from(self.offset).unwrap_or(usize::MAX);
        let count = self.stored.len().saturating_sub(start).min(buffer.len());
        if count > 0 {
            self.stored.read_at(start, &mut buffer[..count])?;
            self.offset += count as u64;
        }
        Ok(count)
    }
}

impl io::Seek for PictureReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.offset = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(delta) => self.offset.checked_add_signed(delta),
            SeekFrom::End(delta) => (self.stored.len() as u64).checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.offset)
    }
}

/// Read a selected picture from Git. Fail on a read error, an empty blob or a mismatched id.
pub(crate) async fn read_blob(
    git: &GitRunner,
    place: Option<&Place>,
    repository: Repository,
    blob: &GitObjectId,
) -> Result<Picture, DiffError> {
    let call = gap::command(&repository, &["cat-file", "blob", blob.as_str()]);
    Picture::verified(git.spool(place, call).await?, blob).await
}

async fn digest<D: Digest>(stored: &GitStorage) -> io::Result<String> {
    let size = stored.len();
    let mut hash = D::new();
    hash.update(format!("blob {size}\0"));
    for start in (0..size).step_by(ARTIFACT_CHUNK_MAX_BYTES) {
        hash.update(
            stored
                .bytes(start..(start + ARTIFACT_CHUNK_MAX_BYTES).min(size))
                .await?,
        );
    }
    Ok(base16ct::lower::encode_string(&hash.finalize()))
}

/// The picture source selected by the service for a read inside WSL.
#[derive(Serialize, Deserialize)]
pub(crate) enum Query {
    /// A checkout path checked against the original file offer on every read.
    Working(PathBuf, FilesystemPath, ReviewFileOffer),
    /// A blob from the captured contents of a plain folder.
    Original(PathBuf, PlainCapture, GitObjectId),
}

impl Query {
    /// Send the selected bytes to the host. Fail on stale files, read errors or transfer timeout.
    pub(crate) async fn serve(self, git: &GitRunner, mut stream: WslStream) -> io::Result<()> {
        let data = wsl::guest_folders(git.spawner())?;
        let spool = self
            .local(git, Some(&data.mounted_data))
            .await
            .map_err(io::Error::other)?;
        timeout(wsl::CALL_DEADLINE, spool.send(&mut stream)).await?
    }

    async fn local(self, git: &GitRunner, data: Option<&Path>) -> Result<GitSpool, DiffError> {
        match self {
            Self::Original(root, capture, blob) => {
                require_absolute(&root)?;
                let folder = capture.folder(data.ok_or(DiffError::Incomplete)?);
                let call = gap::command(
                    &Repository::Checkout(root.clone()),
                    &["cat-file", "blob", blob.as_str()],
                )
                .with_environment("GIT_DIR", folder)
                .with_environment("GIT_WORK_TREE", root);
                Ok(git.spool(None, call).await?)
            }
            Self::Working(root, relative, offer) => {
                require_absolute(&root)?;
                let mut spool = GitSpool::selection(git).await?;
                let mut offset = 0;
                loop {
                    let expected = offer.clone();
                    let (size, bytes) =
                        working::with_file(&root, relative.clone(), None, move |file| {
                            if file.path != Path::new(expected.path.as_str())
                                || file_entry(&expected.path, file.file)? != expected.version.entry
                            {
                                return Ok(None);
                            }
                            Ok(working::read_bytes(file.file, file.facts.size, offset)?
                                .map(|bytes| (file.facts.size, bytes)))
                        })
                        .await?
                        .flatten()
                        .ok_or(DiffError::Incomplete)?;
                    spool.write_all(&bytes).await?;
                    offset += bytes.len() as u64;
                    if offset == size {
                        return Ok(spool);
                    }
                }
            }
        }
    }
}

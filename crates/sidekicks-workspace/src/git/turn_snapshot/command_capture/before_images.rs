//! Original file bytes from a capture or checkout. Read blobs in bounded groups so the
//! daemon holds one group at a time. A capture keeps the repository's objects attached,
//! so those reads still work once the worktree is gone.

use std::collections::HashMap;
use std::io;
use std::ops::Range;
use std::path::Path;

use bytes::Bytes;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;

use super::CommandCaptureService;
use crate::git::cat_file::{
    BlobRequest, CatFileAnswerError, LONGEST_BLOB_FRAME_BYTES, ObjectAnswer, ObjectType,
    object_lines, read_batch_check_answers, read_blob_batch,
};
use crate::git::process::{GitCall, GitError, GitRunner, in_folder};
use crate::git::turn_snapshot::capture::LARGE_FILE_BYTES;
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;
use crate::git::turn_snapshot::repack::CapturedCommit;

/// The most of the blobs' bytes one group's answer holds.
const READ_GROUP_CONTENT_BYTES: u64 = 16 * 1024 * 1024;

/// The most one group's answer holds; a blob whose answer alone passes it is never read.
const READ_GROUP_BYTES: u64 = READ_GROUP_CONTENT_BYTES + LONGEST_BLOB_FRAME_BYTES as u64;

/// What a file held before the command, as its blob in the before-capture reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeforeImage {
    /// The blob's bytes.
    Read(Bytes),
    /// git has no such object.
    Missing,
    /// The blob's answer alone would pass the read bound, so it was not read.
    OverBound {
        /// The blob's size in bytes.
        size: u64,
    },
}

/// Why a before-image read failed.
#[derive(Debug, thiserror::Error)]
pub enum BeforeImageReadError {
    /// A git call failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// git's answer did not read.
    #[error(transparent)]
    Answer(#[from] CatFileAnswerError),
    /// An id named an object that is not a blob, so it is no file's bytes.
    #[error("{} is a {object_type}, not a file's blob", .id.as_str())]
    NotABlob {
        /// The id asked.
        id: GitObjectId,
        /// The type git named.
        object_type: String,
    },
}

/// A command's before-images still to read, one group of blobs at a time, in the order asked.
pub struct BeforeImages<'read> {
    /// The daemon's git.
    git: &'read GitRunner,
    /// Where git runs for the project.
    place: Option<&'read Place>,
    source: BlobSource<'read>,
    /// Each id asked and what git answered of it, in the order asked.
    answers: Vec<(GitObjectId, ObjectAnswer)>,
    /// The groups still to read, as ranges of `answers`.
    groups: std::vec::IntoIter<Range<usize>>,
}

#[derive(Clone, Copy)]
enum BlobSource<'a> {
    Capture(&'a CaptureFolder),
    Checkout(&'a Path),
}

impl CommandCaptureService {
    /// Sizes the blobs `blobs` in the before-capture whose objects are `objects`, running git for
    /// the project at `place`, and plans their read in groups. Fails when git fails, its answer
    /// does not read, or an id names an object that is not a blob.
    pub async fn read_before_images<'read>(
        &'read self,
        place: Option<&'read Place>,
        objects: &'read CapturedCommit,
        blobs: Vec<GitObjectId>,
    ) -> Result<BeforeImages<'read>, BeforeImageReadError> {
        BeforeImages::open(
            &self.git,
            place,
            BlobSource::Capture(objects.capture_folder()),
            blobs,
        )
        .await
    }
}

impl<'read> BeforeImages<'read> {
    /// Read the original Git blobs of a checked tree. Fails
    /// on bad object metadata. Does not fetch missing objects or run filters.
    pub(crate) async fn in_checkout(
        git: &'read GitRunner,
        place: Option<&'read Place>,
        root: &'read Path,
        blobs: Vec<GitObjectId>,
    ) -> Result<Self, BeforeImageReadError> {
        Self::open(git, place, BlobSource::Checkout(root), blobs).await
    }

    async fn open(
        git: &'read GitRunner,
        place: Option<&'read Place>,
        source: BlobSource<'read>,
        blobs: Vec<GitObjectId>,
    ) -> Result<Self, BeforeImageReadError> {
        let answers = if blobs.is_empty() {
            Vec::new()
        } else {
            let call = cat_file_call(source, "--batch-check", object_lines(&blobs));
            let output = git.run(place, call).await?;
            let ids: Vec<&GitObjectId> = blobs.iter().collect();
            read_batch_check_answers(&output.stdout, &ids)?
        };
        for (id, answer) in blobs.iter().zip(&answers) {
            if let ObjectAnswer::Found { object_type, .. } = answer
                && *object_type != ObjectType::Blob
            {
                return Err(BeforeImageReadError::NotABlob {
                    id: id.clone(),
                    object_type: object_type.to_string(),
                });
            }
        }
        let answers: Vec<(GitObjectId, ObjectAnswer)> = blobs.into_iter().zip(answers).collect();
        let groups = plan_batches(&answers, READ_GROUP_BYTES).into_iter();
        Ok(BeforeImages {
            git,
            place,
            source,
            answers,
            groups,
        })
    }

    /// The sizes Git reported without reading any blob payload.
    pub(super) fn sizes(&self) -> impl Iterator<Item = Option<u64>> + '_ {
        self.answers.iter().map(|(_, answer)| match answer {
            ObjectAnswer::Found { size, .. } => Some(*size),
            ObjectAnswer::Missing => None,
        })
    }

    /// Hash each complete blob in its bounded group. Missing or oversized
    /// objects have no digest. Fails on a malformed reply or an interrupted read.
    pub async fn digests<T: Send + 'static>(
        mut self,
        work: &OwnerFolderWork,
        measure: fn(String, &[u8]) -> T,
    ) -> io::Result<HashMap<GitObjectId, T>> {
        let mut digests = HashMap::new();
        while let Some(batch) = self
            .read_group(LARGE_FILE_BYTES)
            .await
            .map_err(io::Error::other)?
        {
            let hashed = work
                .run_blocking(move || {
                    batch
                        .into_iter()
                        .filter_map(|(id, image)| {
                            let BeforeImage::Read(bytes) = image else {
                                return None;
                            };
                            let digest = base16ct::lower::encode_string(&Sha256::digest(&bytes));
                            Some((id, measure(digest, &bytes)))
                        })
                        .collect::<Vec<_>>()
                })
                .await?;
            digests.extend(hashed);
        }
        Ok(digests)
    }

    /// The next group's before-images, each with its id in the order asked, or `None` once every
    /// group is read; a group holding only missing or over-bound blobs runs no git. Fails when git
    /// fails, its answer does not read, or a blob read back is not one.
    pub async fn next_batch(
        &mut self,
    ) -> Result<Option<Vec<(GitObjectId, BeforeImage)>>, BeforeImageReadError> {
        self.read_group(READ_GROUP_BYTES).await
    }

    async fn read_group(
        &mut self,
        content_limit: u64,
    ) -> Result<Option<Vec<(GitObjectId, BeforeImage)>>, BeforeImageReadError> {
        let Some(group) = self.groups.next() else {
            return Ok(None);
        };
        let entries = &self.answers[group];
        let asked: Vec<BlobRequest<'_>> = entries
            .iter()
            .filter_map(|(id, answer)| {
                let ObjectAnswer::Found { size, .. } = *answer else {
                    return None;
                };
                (size <= content_limit && read_bytes(id, answer, READ_GROUP_BYTES).is_some())
                    .then_some(BlobRequest { id, size })
            })
            .collect();
        let answer = if asked.is_empty() {
            Bytes::new()
        } else {
            let ids = object_lines(asked.iter().map(|blob| blob.id));
            let call = cat_file_call(self.source, "--batch", ids);
            Bytes::from(self.git.run(self.place, call).await?.stdout)
        };
        let mut records = read_blob_batch(&answer, &asked)?.into_iter();
        let mut images = Vec::with_capacity(entries.len());
        for (id, object_answer) in entries {
            let image = match object_answer {
                ObjectAnswer::Missing => BeforeImage::Missing,
                ObjectAnswer::Found { size, .. }
                    if *size > content_limit
                        || read_bytes(id, object_answer, READ_GROUP_BYTES).is_none() =>
                {
                    BeforeImage::OverBound { size: *size }
                }
                ObjectAnswer::Found { .. } => {
                    let contents = records.next().expect("one record per requested blob");
                    match contents {
                        // Gone since it was sized, as a gc in the repository can take it.
                        None => BeforeImage::Missing,
                        Some(bytes) => BeforeImage::Read(answer.slice_ref(bytes)),
                    }
                }
            };
            images.push((id.clone(), image));
        }
        Ok(Some(images))
    }
}

// Read from the original object store with replacements disabled.
fn cat_file_call(source: BlobSource<'_>, mode: &str, ids: Vec<u8>) -> GitCall {
    let capture_folder = match source {
        BlobSource::Checkout(root) => {
            let mut arguments = in_folder(root, &USE_REPLACE_REFS_PIN);
            arguments.extend(["cat-file", mode, "--buffer"].map(std::ffi::OsString::from));
            return GitCall::read(arguments)
                .with_environment("GIT_ALLOW_PROTOCOL", "")
                .with_input(ids);
        }
        BlobSource::Capture(folder) => folder,
    };
    let arguments = in_git_folder(
        capture_folder.folder(),
        &[&USE_REPLACE_REFS_PIN],
        &["cat-file", mode, "--buffer"],
    );
    let mut call = GitCall::read(arguments).with_input(ids);
    for (name, value) in capture_folder.write_environment() {
        call = call.with_environment(name, value);
    }
    call
}

// The groups the read runs, as ranges covering every entry in order: each group's blobs answer in
// at most `bound` bytes. A missing blob and one whose answer alone passes `bound` ride in the
// group they fall in and count nothing, since neither is read.
fn plan_batches(answers: &[(GitObjectId, ObjectAnswer)], bound: u64) -> Vec<Range<usize>> {
    let mut groups = Vec::new();
    let (mut start, mut group_bytes) = (0, 0);
    for (position, (id, answer)) in answers.iter().enumerate() {
        let bytes = read_bytes(id, answer, bound).unwrap_or(0);
        if group_bytes + bytes > bound {
            groups.push(start..position);
            (start, group_bytes) = (position, 0);
        }
        group_bytes += bytes;
    }
    if start < answers.len() {
        groups.push(start..answers.len());
    }
    groups
}

// The bytes `--batch` answers a found blob in, its header and its line ends counted, or `None` when
// it is missing or that passes `bound`, so it is not read.
fn read_bytes(id: &GitObjectId, answer: &ObjectAnswer, bound: u64) -> Option<u64> {
    let ObjectAnswer::Found { size, .. } = answer else {
        return None;
    };
    let bytes = BlobRequest { id, size: *size }.reply_bytes();
    (bytes <= bound).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;
    use sidekicks_contracts::repo::git_reads::GitObjectId;
    use sidekicks_std::keyed_lock::KeyedLock;

    use super::{BeforeImage, BeforeImageReadError, BeforeImages, plan_batches};
    use crate::git::cat_file::{ObjectAnswer, ObjectType};
    use crate::git::process::test_git_runner;
    use crate::git::process::test_repository::{git_in, make_test_repository};
    use crate::git::turn_snapshot::capture::GitFloorReports;
    use crate::git::turn_snapshot::command_capture::CommandCaptureService;
    use crate::git::turn_snapshot::command_capture::tests::{command_in, write_files};
    use crate::git::turn_snapshot::repack::CapturePacking;

    const SHA1: &str = "1111111111111111111111111111111111111111";
    const MADE_UP: &str = "0123456789abcdef0123456789abcdef01234567";

    fn object(id: &str) -> GitObjectId {
        GitObjectId::new(id.to_owned()).expect("the test's id is valid")
    }

    // Every image left to read, in order.
    async fn read_all(images: &mut BeforeImages<'_>) -> Vec<(GitObjectId, BeforeImage)> {
        let mut read = Vec::new();
        while let Some(batch) = images.next_batch().await.expect("the batch reads") {
            read.extend(batch);
        }
        read
    }

    // Each two-digit size costs itself plus 50 bytes. The first batch exactly fills the bound
    // even with missing and oversized entries, whose contents are never requested.
    #[test]
    fn batches_account_for_framing_at_the_bound_and_skip_unreadable_blobs() {
        let sizes = [Some(10), None, Some(99), Some(20), None, Some(30), Some(50)];
        let answers: Vec<_> = sizes
            .into_iter()
            .map(|size| {
                let answer = match size {
                    Some(size) => ObjectAnswer::Found {
                        object_type: ObjectType::Blob,
                        size,
                    },
                    None => ObjectAnswer::Missing,
                };
                (object(SHA1), answer)
            })
            .collect();

        assert_eq!(plan_batches(&answers, 130), [0..5, 5..6, 6..7]);
    }

    // Fails when one missing object fails the whole read, or when a tree's bytes are read as a
    // file's.
    #[tokio::test]
    async fn a_missing_blob_reads_missing_and_the_rest_still_read() {
        let git = test_git_runner();
        let root = tempfile::tempdir().expect("the temporary folder is made");
        let repository = make_test_repository(&git, root.path(), "repository").await;
        write_files(&repository, &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        let owner = root.path().join("owner");
        let service = CommandCaptureService::new(
            git.clone(),
            Arc::new(KeyedLock::new()),
            Arc::new(CapturePacking::new(git.clone(), Arc::default())),
            Arc::new(GitFloorReports::default()),
        );
        let before = service
            .capture_before(None, &command_in(&repository, &owner))
            .await
            .expect("the before-capture is taken");
        let a_blob = object(&git_in(&git, &repository, &["hash-object", "a.txt"]).await);
        let b_blob = object(&git_in(&git, &repository, &["hash-object", "b.txt"]).await);
        let asked = vec![a_blob.clone(), object(MADE_UP), b_blob.clone()];

        let mut images = service
            .read_before_images(None, &before.objects, asked)
            .await
            .expect("the blobs are sized");
        let read = read_all(&mut images).await;
        let tree_read = service
            .read_before_images(None, &before.objects, vec![before.tree.clone()])
            .await;

        assert_eq!(
            read,
            [
                (a_blob, BeforeImage::Read(Bytes::from_static(b"a\n"))),
                (object(MADE_UP), BeforeImage::Missing),
                (b_blob, BeforeImage::Read(Bytes::from_static(b"b\n"))),
            ]
        );
        assert!(
            matches!(
                &tree_read,
                Err(BeforeImageReadError::NotABlob { id, object_type })
                    if *id == before.tree && object_type == "tree"
            ),
            "the tree is refused, got {:?}",
            tree_read.as_ref().err()
        );
    }
}

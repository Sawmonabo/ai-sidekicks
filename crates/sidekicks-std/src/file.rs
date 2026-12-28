//! Files: the crash-safe write and removal, publishing without replacing, a read held to a ceiling,
//! a copy to a new path, a copy that hashes as it goes, an open file's clone to a new path, where a
//! file is really reached, the precision of the times a folder keeps, the recursive copy of a tree,
//! the folder of a fetched program's versions, and a file-system step, a tree's removal among them,
//! run off the runtime's threads.

use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read as _, Write};
use std::path::Path;

use sidekicks_platforms::{FileFacts, file_facts_of, file_mode_of};
use tokio::task::JoinError;

use crate::scheduler::budget::run_blocking;

pub mod atomic_write;
pub mod bounded_read;
pub mod clone_open_file;
pub mod clone_or_copy;
pub mod hashing_copy;
pub mod manifest;
pub mod publish_without_replacing;
pub mod real_location;
pub mod removal_after_failure;
pub mod time_precision;
pub mod tree_copy;
pub mod version_folders;

/// Why a blocking file-system step answered nothing: the step's own failure, or its task ending
/// before it answered, which is no fault of the files.
#[derive(Debug, thiserror::Error)]
pub enum BlockingStepError {
    /// The step failed.
    #[error(transparent)]
    Step(io::Error),
    /// The step's task ended before it answered: the step panicked, or the runtime stopped.
    #[error("a blocking file-system step ended before it answered")]
    Ended(#[source] JoinError),
}

/// Hash a freshly opened file whose size is within the caller's limit. Return no
/// digest if the read is short or its size, identity, timestamps or mode changed.
pub fn checked_file_digest(file: &File, facts: FileFacts, mode: u32) -> io::Result<Option<String>> {
    checked_file_digest_while(file, facts, mode, || Ok(()))
}

/// Hash the same checked file, stopping at a chunk boundary if the caller cancels.
pub fn checked_file_digest_while(
    file: &File,
    facts: FileFacts,
    mode: u32,
    check: impl FnMut() -> io::Result<()>,
) -> io::Result<Option<String>> {
    let mut read = 0;
    let digest = hashing_copy::copy_with_sha256(
        &mut file.take(facts.size.saturating_add(1)),
        &mut write_while(io::sink(), check),
        |bytes| read += bytes.len() as u64,
    )?;
    if read != facts.size || file_facts_of(file)? != facts || file_mode_of(file)? != mode {
        return Ok(None);
    }
    Ok(Some(base16ct::lower::encode_string(&digest)))
}

/// Stop a streaming copy or transformation before its next write if `check` fails.
/// Return a non-interrupted error to avoid a transparent retry by `io::copy`.
pub fn write_while(writer: impl Write, check: impl FnMut() -> io::Result<()>) -> impl Write {
    struct Checked<W, F>(W, F);
    impl<W: Write, F: FnMut() -> io::Result<()>> Write for Checked<W, F> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            (self.1)()?;
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    Checked(writer, check)
}

/// Compare two freshly opened regular files from their current positions.
/// Blocks, uses fixed buffers and rejects growth or truncation during the read.
/// Callers retain both handles to recheck ownership before acting on the result.
pub fn same_contents(left: &File, right: &File) -> io::Result<bool> {
    let size = left.metadata()?.len();
    if size != right.metadata()?.len() {
        return Ok(false);
    }
    compare_bytes(left, right, size, size.saturating_add(1))
}

/// Check exactly the bytes a partial copy should have received, without
/// reading past that bound. Both files must start at offset zero. Callers
/// recheck identity, size and timestamps on both handles after the read.
pub fn same_prefix(left: &File, right: &File, size: u64) -> io::Result<bool> {
    compare_bytes(left, right, size, size)
}

fn compare_bytes(left: &File, right: &File, size: u64, bound: u64) -> io::Result<bool> {
    let mut left = BufReader::new(left.take(bound));
    let mut right = BufReader::new(right.take(bound));
    let mut compared = 0;
    loop {
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        let count = a.len().min(b.len());
        if count == 0 {
            return Ok(a.is_empty() && b.is_empty() && compared == size);
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
        compared += count as u64;
        left.consume(count);
        right.consume(count);
    }
}

/// Runs `step`, a blocking file-system step, on tokio's blocking threads and answers its result,
/// so it must run inside a tokio runtime; the step is measured on the meter of the metered run
/// whose task calls, if any. Fails with [`BlockingStepError::Step`] as the step fails, and with
/// [`BlockingStepError::Ended`] where it panicked.
pub async fn run_on_blocking_thread<T: Send + 'static>(
    step: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, BlockingStepError> {
    run_blocking(step)
        .await
        .map_err(BlockingStepError::Ended)?
        .map_err(BlockingStepError::Step)
}

/// Removes `path` and everything under it as `sidekicks_platforms::remove_tree` does, as a step
/// [`run_on_blocking_thread`] runs; a path already gone is `Ok`. Fails with the removal's error, or
/// with an error of its own when the removal's task did not run to its end.
pub async fn remove_tree_awaited(path: &Path) -> io::Result<()> {
    let path = path.to_path_buf();
    run_on_blocking_thread(move || sidekicks_platforms::remove_tree(&path))
        .await
        .map_err(io::Error::from)
}

impl From<BlockingStepError> for io::Error {
    /// The step's own error as it is; an ended task as an error of kind `Other` carrying it, for a
    /// caller whose every failure reads alike.
    fn from(error: BlockingStepError) -> Self {
        match error {
            BlockingStepError::Step(error) => error,
            ended @ BlockingStepError::Ended(_) => io::Error::other(ended),
        }
    }
}

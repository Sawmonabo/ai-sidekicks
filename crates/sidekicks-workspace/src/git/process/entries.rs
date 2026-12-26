//! A Git listing streams one entry at a time. A local blob reader takes fixed-size
//! chunks instead, including when a single line would exceed the output bound.

use std::io;
use std::process::Stdio;

use sidekicks_contracts::place::Place;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_platforms::{ChildTreeOutputError, read_bounded_to_end};
use sidekicks_std::child_run::{ChildRead, end_failed_tree};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};

use super::{GitCall, GitError, GitRunner, exited_failure};

/// The result a checked local read retains. Both modes bound standard error.
pub(crate) enum GitRead<T> {
    /// Retain standard output within the runner's limit.
    Buffered,
    /// Fold NUL-delimited fields into the caller's state.
    Records {
        /// Apply the output limit to the whole stream when retaining all records.
        bound_total: bool,
        /// A missing final separator supplies `None` instead of a complete field.
        consume: fn(&mut T, Option<&[u8]>),
    },
}

impl<T: Send + 'static> GitRead<T> {
    pub(super) fn output<R: Send + 'static>(self, bound: usize) -> ChildRead<(R, T)> {
        let Self::Records {
            bound_total,
            consume,
        } = self
        else {
            return ChildRead::Buffered(bound);
        };
        let mut entry = Vec::new();
        let mut remaining = bound;
        ChildRead::Streamed {
            bound,
            drain: Box::new(move |(_, state), chunk| {
                let Some(mut bytes) = chunk else {
                    if !entry.is_empty() {
                        consume(state, None);
                    }
                    return Ok(());
                };
                if bound_total {
                    remaining = remaining
                        .checked_sub(bytes.len())
                        .ok_or(ChildTreeOutputError::TooLarge { bound })?;
                }
                while take_entry(&mut bytes, &mut entry, 0, bound)? {
                    consume(state, Some(&entry));
                    entry.clear();
                }
                Ok(())
            }),
        }
    }
}

impl GitRunner {
    /// Runs `call` for a project at `place` as [`run`](Self::run) does, but hands each entry of its
    /// standard output to `on_entry` as git prints it, without the `separator` that ends it, and
    /// answers what git printed on its standard error, as [`GitOutput::stderr`] holds it for
    /// `run`. Each entry and the standard error keep to the runner's output bound, and the whole
    /// call to its time. Fails as `run` does, with `NotStartable` for a call given input, and with
    /// `Exited` holding no standard output.
    ///
    /// [`GitOutput::stderr`]: super::GitOutput::stderr
    pub(crate) async fn run_by_entry(
        &self,
        place: Option<&Place>,
        call: GitCall,
        separator: u8,
        mut on_entry: impl FnMut(&[u8]) + Send,
    ) -> Result<String, GitError> {
        if let Some(Place::Wsl(place)) = place {
            if call.input.is_some() {
                return Err(GitError::NotStartable);
            }
            return super::transport::entries(self, place, call, separator, &mut on_entry).await;
        }
        self.local_output(
            call,
            Output::Entries(separator, EntryTarget::Local(&mut on_entry)),
        )
        .await
    }

    /// Spool a blob in blocks on its owning disk. Charge and index each block
    /// before writing it. A failure drops the child and its incomplete output.
    pub(crate) async fn spool_blob(
        &self,
        call: GitCall,
        file: &mut tokio::fs::File,
        block_size: usize,
        mut consume: impl FnMut(&[u8]) -> io::Result<()> + Send,
    ) -> Result<(), GitError> {
        self.local_output(call, Output::Blob(file, block_size, &mut consume))
            .await?;
        Ok(())
    }

    pub(super) async fn local_output(
        &self,
        call: GitCall,
        output: Output<'_>,
    ) -> Result<String, GitError> {
        if call.input.is_some() {
            return Err(GitError::NotStartable);
        }
        let executable = self.local_executable().await?;
        let timeout = call.timeout.map_or(self.limits.timeout, |timeout| {
            timeout.min(self.limits.timeout)
        });
        let prepared = self.prepare(&executable, call).await?;
        let mut child = self
            .start_git(
                &executable,
                prepared.arguments,
                prepared.environment,
                Vec::new(),
                false,
                Stdio::piped(),
            )
            .await?;
        let stdout = child
            .take_stdout()
            .expect("a listing's standard output is piped");
        let stderr = child
            .take_stderr()
            .expect("a git call's standard error is piped");
        let bound = self.limits.output_bytes;
        // A read runs no hook and no file-watch helper, so no process git leaves behind holds a
        // pipe open past its exit.
        let ran = tokio::time::timeout(timeout, async {
            let ((), stderr) =
                tokio::try_join!(output.read(stdout, bound), read_stderr(stderr, bound),)?;
            let status = child.wait().await.map_err(GitError::Read)?;
            Ok::<_, GitError>((status, stderr))
        })
        .await;
        let failure = match ran {
            Ok(Ok((status, stderr))) if status.success() => return Ok(stderr),
            Ok(Ok((status, stderr))) => return Err(exited_failure(status, Vec::new(), stderr)),
            Ok(Err(failure)) => failure,
            Err(_elapsed) => GitError::TimedOut { timeout },
        };
        end_failed_tree(&self.tree_ends, child);
        Err(failure)
    }
}

pub(super) enum Output<'a> {
    Entries(u8, EntryTarget<'a>),
    Blob(
        &'a mut tokio::fs::File,
        usize,
        &'a mut (dyn FnMut(&[u8]) -> io::Result<()> + Send),
    ),
}

impl Output<'_> {
    async fn read(self, mut stream: impl AsyncRead + Unpin, bound: usize) -> Result<(), GitError> {
        match self {
            Self::Entries(separator, mut target) => {
                read_entries(stream, separator, bound, &mut target)
                    .await
                    .map_err(GitError::from)
            }
            Self::Blob(file, block_size, consume) => {
                let mut buffer = vec![0; block_size];
                let mut filled = 0;
                loop {
                    let read = stream
                        .read(&mut buffer[filled..])
                        .await
                        .map_err(GitError::Read)?;
                    filled += read;
                    if filled > 0 && (read == 0 || filled == block_size) {
                        consume(&buffer[..filled]).map_err(GitError::Read)?;
                        file.write_all(&buffer[..filled])
                            .await
                            .map_err(GitError::Read)?;
                        filled = 0;
                    }
                    if read == 0 {
                        return file.flush().await.map_err(GitError::Read);
                    }
                }
            }
        }
    }
}

pub(super) enum EntryTarget<'a> {
    Local(&'a mut (dyn FnMut(&[u8]) + Send)),
    Distribution(&'a mut WslStream),
}

impl EntryTarget<'_> {
    async fn deliver(&mut self, entry: &[u8]) -> Result<(), ChildTreeOutputError> {
        match self {
            Self::Local(consume) => consume(entry),
            Self::Distribution(stream) => {
                stream
                    .write_u64(entry.len() as u64)
                    .await
                    .map_err(ChildTreeOutputError::Io)?;
                stream
                    .write_all(entry)
                    .await
                    .map_err(ChildTreeOutputError::Io)?;
            }
        }
        Ok(())
    }
}

// Listings accept a last entry without a separator. Record consumers require the terminator.
async fn read_entries(
    stream: impl AsyncRead + Unpin,
    separator: u8,
    bound: usize,
    on_entry: &mut EntryTarget<'_>,
) -> Result<(), ChildTreeOutputError> {
    let mut reader = BufReader::new(stream);
    let mut entry = Vec::new();
    loop {
        let mut bytes = reader.fill_buf().await.map_err(ChildTreeOutputError::Io)?;
        if bytes.is_empty() {
            if !entry.is_empty() {
                on_entry.deliver(&entry).await?;
            }
            return Ok(());
        }
        let length = bytes.len();
        while take_entry(&mut bytes, &mut entry, separator, bound)? {
            on_entry.deliver(&entry).await?;
            entry.clear();
        }
        reader.consume(length);
    }
}

// Only the unfinished entry survives between chunks, including the final drain at exit.
fn take_entry(
    bytes: &mut &[u8],
    entry: &mut Vec<u8>,
    separator: u8,
    bound: usize,
) -> Result<bool, ChildTreeOutputError> {
    let end = memchr::memchr(separator, bytes);
    let length = end.unwrap_or(bytes.len());
    if length > bound - entry.len() {
        return Err(ChildTreeOutputError::TooLarge { bound });
    }
    entry.extend_from_slice(&bytes[..length]);
    *bytes = &bytes[length + usize::from(end.is_some())..];
    Ok(end.is_some())
}

// `stream` read to its end as UTF-8, any other byte replaced. Fails with `OutputTooLarge` past
// `bound`, else the read's error.
async fn read_stderr(mut stream: impl AsyncRead + Unpin, bound: usize) -> Result<String, GitError> {
    let mut bytes = Vec::new();
    read_bounded_to_end(Some(&mut stream), &mut bytes, bound).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

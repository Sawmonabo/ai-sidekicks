//! The daemon serializes both PDF passes. A canceled call still owns the worker and its memory
//! until the child has been stopped and reaped.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{ChildTree, Spawner, start_child_tree};
use sidekicks_queue::memory_gate::MemoryGate;
use sidekicks_std::helper_mode::error_output::read_error_output_tail;
use tempfile::TempPath;
use tokio::io::AsyncReadExt as _;
use tokio::process::{ChildStdout, Command};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::first_page::pixel_length;
use super::{DRAW_STEP, INGEST_MODE, MEASURE_STEP};
use crate::admission::UploadAdmission;
use crate::ingest::limits::COPY_BUFFER_BYTES;
use crate::payload_store::ContentHash;
use crate::picture_size::read_generated_png;
use crate::publish::open_spool;
use crate::refusals::ArtifactError;

const STEP_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_millis(500);
const ERROR_OUTPUT_KEPT_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
enum IngestChildError {
    #[error("the ingest worker could not be run")]
    Run(#[from] io::Error),
    #[error("the preview could not be spooled")]
    Spool(#[from] ArtifactError),
    #[error("the ingest worker task ended")]
    Interrupted(#[from] tokio::task::JoinError),
    #[error("the ingest worker took longer than its time bound")]
    TimedOut,
    #[error("the PDF does not fit in memory")]
    TooLarge,
    #[error("the ingest worker was canceled")]
    Canceled,
    #[error("the ingest worker's answer could not be read")]
    UnreadableAnswer,
    #[error("the ingest worker ended {status}: {error_output}")]
    Failed {
        status: ExitStatus,
        error_output: String,
    },
}

struct Measure {
    page_count: u32,
    size: ArtifactPictureSize,
}

/// The private spool and the manifest data for one worker-generated PNG.
pub(crate) struct DrawnFirstPage {
    /// The spool is unlinked on drop unless the store has already taken it.
    pub(crate) spool: TempPath,
    /// The picture's digest.
    pub(crate) content_hash: ContentHash,
    /// The length of the PNG alone, excluding the worker's count line.
    pub(crate) size_bytes: SafeInt<0>,
    /// Page one at twice the PDF's point size.
    pub(crate) size: ArtifactPictureSize,
    /// The number of pages in the source PDF.
    pub(crate) page_count: u32,
}

/// Starts one short-lived ingest process at a time through the daemon's spawner and memory gate.
pub struct IngestWorker {
    spawner: Spawner,
    program: PathBuf,
    memory_gate: Arc<MemoryGate>,
    available: Arc<Semaphore>,
    stop: CancellationToken,
}

impl IngestWorker {
    /// Shares the daemon program, admission gate and shutdown signal across all ingest paths.
    pub fn new(
        spawner: Spawner,
        program: PathBuf,
        memory_gate: Arc<MemoryGate>,
        stop: CancellationToken,
    ) -> Self {
        Self {
            spawner,
            program,
            memory_gate,
            available: Arc::new(Semaphore::new(1)),
            stop,
        }
    }

    /// Returns no preview on a failed step. The caller still stores the original PDF.
    pub(crate) async fn first_page(
        self: &Arc<Self>,
        source: &Path,
        file_bytes: u64,
        admission: Arc<UploadAdmission>,
    ) -> Option<DrawnFirstPage> {
        let permit = tokio::select! {
            () = self.stop.cancelled() => return None,
            permit = Arc::clone(&self.available).acquire_owned() =>
                permit.expect("the ingest semaphore never closes"),
        };
        let worker = Arc::clone(self);
        let source = source.to_owned();
        let stop = self.stop.child_token();
        let _cancel_on_drop = stop.clone().drop_guard();
        let answer = tokio::spawn(async move {
            let _permit = permit;
            worker.draw(&source, file_bytes, &admission, &stop).await
        })
        .await
        .map_err(IngestChildError::from)
        .and_then(std::convert::identity);
        match answer {
            Ok(page) => Some(page),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "could not generate the PDF preview"
                );
                None
            }
        }
    }

    async fn draw(
        &self,
        source: &Path,
        file_bytes: u64,
        admission: &UploadAdmission,
        stop: &CancellationToken,
    ) -> Result<DrawnFirstPage, IngestChildError> {
        let measure = self
            .run(source, file_bytes, MEASURE_STEP, 0, stop, read_measure)
            .await?;
        let pixels = measure.size.width.get() * measure.size.height.get();
        self.run(source, file_bytes, DRAW_STEP, pixels, stop, |output| {
            read_draw(output, admission, measure)
        })
        .await
    }

    async fn run<Answer, Reading>(
        &self,
        source: &Path,
        file_bytes: u64,
        step: &'static str,
        pixels: u64,
        stop: &CancellationToken,
        read: impl FnOnce(ChildStdout) -> Reading,
    ) -> Result<Answer, IngestChildError>
    where
        Reading: Future<Output = Result<Answer, IngestChildError>>,
    {
        // The run producing this PDF may hold its own reservation until the write returns.
        let _reservation = tokio::select! {
            biased;
            () = stop.cancelled() => return Err(IngestChildError::Canceled),
            admitted = timeout(STEP_TIMEOUT, self.memory_gate.admit_ingest(file_bytes, pixels)) =>
                admitted.map_err(|_elapsed| IngestChildError::TimedOut)?.ok_or(IngestChildError::TooLarge)?,
        };
        // Pass just the read-only spool as stdin. No file name or inherited environment crosses.
        let input = tokio::fs::File::open(source).await?.into_std().await;
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .arg(INGEST_MODE)
            .arg(step)
            .arg(file_bytes.to_string())
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = self
            .spawner
            .run(move || start_child_tree(command, std::process::id()))
            .await??;
        let stdout = child.take_stdout().expect("the worker's output is piped");
        let stderr = child
            .take_stderr()
            .expect("the worker's error stream is piped");
        // Drain both pipes even on a short answer so a failed bind or render keeps its cause.
        let run = async {
            let (answer, error_output, exited) = tokio::join!(
                read(stdout),
                read_error_output_tail(stderr, ERROR_OUTPUT_KEPT_BYTES),
                child.wait_for_exit(),
            );
            exited?;
            Ok::<_, IngestChildError>((answer, error_output?))
        };
        let result = tokio::select! {
            () = stop.cancelled() => Err(IngestChildError::Canceled),
            finished = timeout(STEP_TIMEOUT, run) =>
                finished.unwrap_or(Err(IngestChildError::TimedOut)),
        };
        if result.is_err() {
            stop_worker(&mut child).await?;
        } else {
            // Keep the leader unreaped until no process in its group can be left running.
            child.end_tree().await?;
        }
        let (answer, error_output) = result?;
        let status = child.wait().await?;
        if !status.success() {
            return Err(IngestChildError::Failed {
                status,
                error_output,
            });
        }
        answer
    }
}

async fn stop_worker(child: &mut ChildTree) -> io::Result<()> {
    if let Err(error) = child.ask_tree_to_stop().await {
        child.end_tree().await?;
        return Err(error);
    }
    let stopped = timeout(STOP_GRACE, child.wait_for_exit()).await;
    let ended = child.end_tree().await;
    stopped.unwrap_or(Ok(())).and(ended)
}

async fn read_measure(stdout: ChildStdout) -> Result<Measure, IngestChildError> {
    let mut line = String::new();
    stdout.take(129).read_to_string(&mut line).await?;
    let mut words = line.split_ascii_whitespace();
    let page_count = words
        .next()
        .and_then(|word| word.parse::<u32>().ok())
        .filter(|count| *count > 0)
        .ok_or(IngestChildError::UnreadableAnswer)?;
    let mut dimension = || {
        let points = words.next()?.parse().ok()?;
        SafeInt::new(u64::try_from(pixel_length(points).ok()?).ok()?)
    };
    let width = dimension().ok_or(IngestChildError::UnreadableAnswer)?;
    let height = dimension().ok_or(IngestChildError::UnreadableAnswer)?;
    if words.next().is_some() || line.len() > 128 || !line.ends_with('\n') {
        return Err(IngestChildError::UnreadableAnswer);
    }
    Ok(Measure {
        page_count,
        size: ArtifactPictureSize { width, height },
    })
}

async fn read_draw(
    mut stdout: ChildStdout,
    admission: &UploadAdmission,
    measure: Measure,
) -> Result<DrawnFirstPage, IngestChildError> {
    let count = format!("{}\n", measure.page_count);
    let mut line = vec![0; count.len()];
    stdout.read_exact(&mut line).await?;
    if line != count.as_bytes() {
        return Err(IngestChildError::UnreadableAnswer);
    }
    let (spool, mut file) = open_spool(admission.spool_folder()).await?;
    // Four color bytes per pixel, one filter byte per line, plus zlib and chunk framing.
    let limit = (measure.size.width.get() * measure.size.height.get())
        .saturating_mul(6)
        .saturating_add(4096);
    let mut hash = Sha256::new();
    let mut size = 0_u64;
    let mut chunk = Vec::with_capacity(COPY_BUFFER_BYTES);
    loop {
        chunk.clear();
        let read = (&mut stdout)
            .take(COPY_BUFFER_BYTES as u64)
            .read_to_end(&mut chunk)
            .await?;
        if read == 0 {
            break;
        }
        size += read as u64;
        if size > limit {
            return Err(IngestChildError::UnreadableAnswer);
        }
        hash.update(&chunk);
        admission.write_preview_chunk(&mut file, &chunk).await?;
    }
    drop(file);
    let size_bytes = SafeInt::new(size).ok_or(IngestChildError::UnreadableAnswer)?;
    let content_hash = ContentHash::of_sha256(&hash.finalize());
    tokio::task::spawn_blocking(move || {
        if read_generated_png(&spool)?.as_ref() != Some(&measure.size) {
            return Err(IngestChildError::UnreadableAnswer);
        }
        Ok(DrawnFirstPage {
            spool,
            content_hash,
            size_bytes,
            size: measure.size,
            page_count: measure.page_count,
        })
    })
    .await?
}

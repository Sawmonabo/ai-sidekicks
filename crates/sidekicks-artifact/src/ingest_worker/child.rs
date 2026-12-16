//! The daemon's side of one ingest worker run: the `ingest` child started on the spawner, the file
//! fed on its standard input, its answer read from its standard output, and the run bounded in
//! time.

use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use sidekicks_platforms::Spawner;
use sidekicks_std::helper_mode::child::start_helper_mode_child;
use sidekicks_std::helper_mode::error_output::read_error_output_tail;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

use crate::ingest_worker::first_page::{DrawnFirstPage, FirstPageMeasure};
use crate::ingest_worker::{INGEST_DRAW_STEP, INGEST_MEASURE_STEP, INGEST_MODE};

/// How long one worker run may take before the child is ended and its preview refused; a daemon
/// figure of its own, so a file that stalls `PDFium` cannot hold the one worker.
pub const INGEST_WORKER_TIME_BOUND: Duration = Duration::from_secs(30);

// The error output kept for a failed run's refusal.
const ERROR_OUTPUT_KEPT_BYTES: usize = 4096;

/// Why one worker run gave no answer; each refuses that file's preview only.
#[derive(Debug, thiserror::Error)]
pub enum IngestChildError {
    /// The child could not start, or its streams failed.
    #[error("the ingest worker could not be run: {0}")]
    Run(#[from] io::Error),
    /// The run passed [`INGEST_WORKER_TIME_BOUND`]; the child was ended.
    #[error("the ingest worker took longer than its time bound")]
    TimedOut,
    /// The child's answer does not read as the step's answer.
    #[error("the ingest worker's answer could not be read")]
    UnreadableAnswer,
    /// The child exited with a failure.
    #[error("the ingest worker ended {status}: {error_output}")]
    Failed {
        /// How the child ended.
        status: ExitStatus,
        /// The tail of its error output.
        error_output: String,
    },
}

/// Runs `program`, the daemon's own, in the `ingest` mode's `step` on `spawner`'s thread, feeds it
/// `file_bytes` and answers what it wrote on standard output. The child is ended when the run
/// passes [`INGEST_WORKER_TIME_BOUND`] or the returned future drops. Fails as the start, a stream,
/// the time bound or the child's exit fails.
pub async fn run_ingest_child(
    spawner: &Spawner,
    program: &Path,
    step: &str,
    file_bytes: &[u8],
) -> Result<Vec<u8>, IngestChildError> {
    let mut command = Command::new(program);
    command
        .arg(INGEST_MODE)
        .arg(step)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = start_helper_mode_child(spawner, command).await?;
    let mut standard_input = child
        .stdin
        .take()
        .expect("the child's standard input is piped");
    let mut standard_output = child
        .stdout
        .take()
        .expect("the child's standard output is piped");
    let standard_error = child
        .stderr
        .take()
        .expect("the child's standard error is piped");
    let feeding = async {
        standard_input.write_all(file_bytes).await?;
        // Closed, so the worker reads the file's end.
        drop(standard_input);
        Ok::<_, io::Error>(())
    };
    let mut answer = Vec::new();
    let run = async {
        let (fed, read, tail, status) = tokio::join!(
            feeding,
            standard_output.read_to_end(&mut answer),
            read_error_output_tail(standard_error, ERROR_OUTPUT_KEPT_BYTES),
            child.wait()
        );
        fed?;
        read?;
        Ok::<_, io::Error>((status?, tail?))
    };
    // Past the bound the run stops waiting; the child is killed as its handle drops on return.
    let (status, error_output) = tokio::time::timeout(INGEST_WORKER_TIME_BOUND, run)
        .await
        .map_err(|_elapsed| IngestChildError::TimedOut)??;
    if !status.success() {
        return Err(IngestChildError::Failed {
            status,
            error_output,
        });
    }
    Ok(answer)
}

/// Runs the measure step over the PDF in `file_bytes`, as [`run_ingest_child`] runs a step, and
/// reads its page count and page 1's size in points. Fails as the run fails, or with
/// [`IngestChildError::UnreadableAnswer`].
pub async fn measure_in_child(
    spawner: &Spawner,
    program: &Path,
    file_bytes: &[u8],
) -> Result<FirstPageMeasure, IngestChildError> {
    let answer = run_ingest_child(spawner, program, INGEST_MEASURE_STEP, file_bytes).await?;
    let text =
        std::str::from_utf8(&answer).map_err(|_not_text| IngestChildError::UnreadableAnswer)?;
    let mut words = text.split_whitespace();
    let mut next_word = || words.next().ok_or(IngestChildError::UnreadableAnswer);
    let page_count = next_word()?
        .parse()
        .map_err(|_not_count| IngestChildError::UnreadableAnswer)?;
    let width_points = next_word()?
        .parse()
        .map_err(|_not_size| IngestChildError::UnreadableAnswer)?;
    let height_points = next_word()?
        .parse()
        .map_err(|_not_size| IngestChildError::UnreadableAnswer)?;
    Ok(FirstPageMeasure {
        page_count,
        width_points,
        height_points,
    })
}

/// Runs the draw step over the PDF in `file_bytes`, as [`run_ingest_child`] runs a step, and reads
/// its page count and page 1's PNG. Fails as the run fails, or with
/// [`IngestChildError::UnreadableAnswer`] for an answer that is not a count line and a PNG.
pub async fn draw_in_child(
    spawner: &Spawner,
    program: &Path,
    file_bytes: &[u8],
) -> Result<DrawnFirstPage, IngestChildError> {
    let mut answer = run_ingest_child(spawner, program, INGEST_DRAW_STEP, file_bytes).await?;
    let line_end = answer
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(IngestChildError::UnreadableAnswer)?;
    let page_count = std::str::from_utf8(&answer[..line_end])
        .ok()
        .and_then(|count| count.parse().ok())
        .ok_or(IngestChildError::UnreadableAnswer)?;
    let png_bytes = answer.split_off(line_end + 1);
    if !png_bytes.starts_with(PNG_SIGNATURE) {
        return Err(IngestChildError::UnreadableAnswer);
    }
    Ok(DrawnFirstPage {
        page_count,
        png_bytes,
    })
}

// The eight bytes every PNG starts with.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

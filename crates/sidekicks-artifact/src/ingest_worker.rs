//! The ingest worker: the throwaway child process the `ingest` mode runs to draw a file's preview,
//! reading the file on standard input and writing its answer on standard output. It holds no key,
//! socket, database handle or session state, so a crafted file that breaks the drawing library
//! ends only this child. Only numbers and pixels leave it.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use sidekicks_std::standard_error::write_error_line;

use crate::ingest_worker::first_page::{FirstPageError, draw_first_page, measure_first_page};

pub mod child;
pub mod first_page;

/// The helper mode's word on the program's command line, read by the program's dispatch and by
/// the daemon that starts the child.
pub const INGEST_MODE: &str = "ingest";

/// The step word that answers page 1's size in points and the page count, so the memory gate
/// can admit the draw against the picture's exact pixels before it is drawn.
pub const INGEST_MEASURE_STEP: &str = "measure";

/// The step word that answers the page count and page 1 drawn as a PNG.
pub const INGEST_DRAW_STEP: &str = "draw";

/// How many pixels one point of a page becomes in the drawn first page: a US Letter page of
/// 612 × 792 points is drawn at 1224 × 1584.
pub const DRAWN_PIXELS_PER_POINT: f32 = 2.0;

/// The drawn picture's pixel length for a page length in points; the worker draws at this size
/// and the daemon admits the draw against it, so both read it here.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a page's length is a small positive float, and the cast saturates past either end"
)]
pub fn drawn_pixels(points: f32) -> u32 {
    (points * DRAWN_PIXELS_PER_POINT).round() as u32
}

/// Runs the ingest worker's step named by `step`, the file read from standard input; answers
/// success once the step's answer is written, and failure with why on standard error otherwise.
pub fn run_ingest_worker(step: &str) -> ExitCode {
    match run_step(step) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_line(&format!("the ingest worker failed: {error}"));
            ExitCode::FAILURE
        }
    }
}

/// Why one run of the ingest worker gave no answer.
#[derive(Debug, thiserror::Error)]
enum IngestWorkerError {
    /// The step word is not one the worker knows.
    #[error("no step {0}")]
    UnknownStep(String),
    /// Reading the file or writing the answer failed.
    #[error("the standard streams failed: {0}")]
    Streams(#[from] io::Error),
    /// The first page could not be read or drawn.
    #[error(transparent)]
    FirstPage(#[from] FirstPageError),
}

fn run_step(step: &str) -> Result<(), IngestWorkerError> {
    if step != INGEST_MEASURE_STEP && step != INGEST_DRAW_STEP {
        return Err(IngestWorkerError::UnknownStep(step.to_owned()));
    }
    let mut file_bytes = Vec::new();
    io::stdin().lock().read_to_end(&mut file_bytes)?;
    let mut output = io::stdout().lock();
    if step == INGEST_MEASURE_STEP {
        let measure = measure_first_page(&file_bytes)?;
        writeln!(
            output,
            "{} {} {}",
            measure.page_count, measure.width_points, measure.height_points
        )?;
    } else {
        let drawn = draw_first_page(&file_bytes)?;
        writeln!(output, "{}", drawn.page_count)?;
        output.write_all(&drawn.png_bytes)?;
    }
    output.flush()?;
    Ok(())
}

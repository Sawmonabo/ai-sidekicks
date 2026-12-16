//! A throwaway child reads one file from standard input. Only measurements and pixels leave it.

use std::io::{self, Read as _, Write as _};
use std::process::ExitCode;

use sidekicks_std::standard_error::write_error_line;

use first_page::{FirstPageError, render_first_page};

mod child;
mod first_page;

pub(crate) use child::DrawnFirstPage;
pub use child::IngestWorker;

/// The daemon's helper mode for an ingest step.
pub const INGEST_MODE: &str = "ingest";

const MEASURE_STEP: &str = "measure";
const DRAW_STEP: &str = "draw";

#[derive(Debug, thiserror::Error)]
enum IngestWorkerError {
    #[error("unknown ingest step")]
    UnknownStep,
    #[error("the input length is invalid")]
    Length(#[from] std::num::ParseIntError),
    #[error("the input does not fit in memory")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error("the standard streams failed: {0}")]
    Streams(#[from] io::Error),
    #[error(transparent)]
    FirstPage(#[from] FirstPageError),
}

/// Runs one step over the admitted number of bytes. Reports any failure on standard error.
pub fn run_ingest_worker(step: &str, length: &str) -> ExitCode {
    match run_step(step, length) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_line(&format!("the ingest worker failed: {error}"));
            ExitCode::FAILURE
        }
    }
}

fn run_step(step: &str, length: &str) -> Result<(), IngestWorkerError> {
    let draw = match step {
        MEASURE_STEP => false,
        DRAW_STEP => true,
        _ => return Err(IngestWorkerError::UnknownStep),
    };
    // A growing Vec would briefly hold a second copy outside the reservation.
    let size = length.parse::<usize>()?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.resize(size, 0);
    let mut input = io::stdin().lock();
    input.read_exact(&mut bytes)?;
    if input.read(&mut [0])? != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the input grew").into());
    }
    let mut output = io::BufWriter::new(io::stdout().lock());
    render_first_page(&bytes, draw, &mut output)?;
    output.flush()?;
    Ok(())
}

//! The precision of the modification times a folder keeps: file systems keep a time to a
//! nanosecond (APFS, ext4), 100 ns (NTFS), 10 ms (exFAT) or two seconds (FAT).

use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// The coarsest modification-time precision any supported file system keeps: FAT's two seconds,
/// the precision of a folder that keeps no time a probe set to the second.
pub const COARSEST_TIME_PRECISION: Duration = Duration::from_secs(2);

// An even second well inside every file system's range, FAT's from 1980 among them, that a probe
// adds each fraction to.
const TIME_PROBE_BASE: Duration = Duration::from_secs(1_700_000_000);

/// The precision of the modification times `folder` keeps: a file there is given a time 1 ns past
/// an even second, then 10 ns, 100 ns and so on up to 1 s, and the first that reads back whole is
/// it. Use two seconds when none does. Blocking. Fails when the temporary file cannot
/// be made, timed or read.
pub fn probe_time_precision(folder: &Path) -> io::Result<Duration> {
    measure_time_precision(&tempfile::tempfile_in(folder)?)
}

/// Measure on an already selected temporary file. Changes its modification time.
pub fn measure_time_precision(file: &File) -> io::Result<Duration> {
    let base = UNIX_EPOCH + TIME_PROBE_BASE;
    let mut fraction = Duration::from_nanos(1);
    let precision = loop {
        let set = base + fraction;
        file.set_modified(set)?;
        if file.metadata()?.modified()? == set {
            break fraction;
        }
        if fraction >= Duration::from_secs(1) {
            break COARSEST_TIME_PRECISION;
        }
        fraction *= 10;
    };
    Ok(precision)
}

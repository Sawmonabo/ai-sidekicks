//! A diagnostic bucket kept as newline-delimited JSON, one file per local day in the bucket's own
//! folder: each record is one line stamped with the instant it was recorded, written straight to
//! the day's file on a blocking thread so the last line before an end is kept and no async thread
//! waits on the disk. The expiry deletes a day's file whole once it is past
//! `Keep diagnostic logs for`. A failed write loses its record, which a diagnostic log may, and is
//! told in the service log at warn the first time since a write succeeded and at debug after; the
//! part of its line it wrote is cut off again, so the next record starts a line of its own.

use std::error::Error;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jiff::Zoned;
use jiff::civil::Date;
use serde::Serialize;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};

/// A bucket's day files: `<YYYY-MM-DD>.ndjson`, the local day its lines were recorded on.
pub(crate) struct DailyFileBucket {
    files: Arc<DayFiles>,
}

// The bucket's folder and the file of the day the last line was recorded on, held open for the
// next; shared with the blocking thread each write runs on.
struct DayFiles {
    data: RemovalRoot,
    folder: PathBuf,
    open_day: Mutex<Option<OpenDay>>,
    // Whether a write failed since the last one succeeded, so only the first loss logs at warn.
    write_failure_episode: FailureEpisode,
}

struct OpenDay {
    day: Date,
    folder: StoredTree,
    name: PathBuf,
    // Append with the kernel's end-of-file guarantee. Windows requires a separate
    // writable handle on the same file to roll back a partial append.
    original: File,
    writer: File,
}

// One line: the record's own members beside the instant it was recorded, in the stored form.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StampedRecord<'record, Record> {
    recorded_at: WireInstant,
    #[serde(flatten)]
    record: &'record Record,
}

impl DailyFileBucket {
    /// A bucket writing its day files into `folder`, made private at the first record.
    pub(crate) fn new(data: &RemovalRoot, folder: PathBuf) -> Self {
        Self {
            files: Arc::new(DayFiles {
                data: data.clone(),
                folder,
                open_day: Mutex::new(None),
                write_failure_episode: FailureEpisode::default(),
            }),
        }
    }

    /// Appends `record`, whose members serialize as a JSON object, as one line of today's file,
    /// written on a blocking thread; resolves once the line is written or its loss told.
    pub(crate) async fn append<Record: Serialize>(&self, record: &Record) {
        let now = Zoned::now();
        let line = serde_json::to_vec(&StampedRecord {
            recorded_at: WireInstant::from_timestamp(now.timestamp())
                .expect("the clock reads after year 0000"),
            record,
        });
        let written = match line {
            Ok(mut line) => {
                line.push(b'\n');
                let files = Arc::clone(&self.files);
                tokio::task::spawn_blocking(move || files.write_line(now.date(), &line))
                    .await
                    .unwrap_or_else(|interrupted| Err(io::Error::other(interrupted)))
            }
            Err(failure) => Err(failure.into()),
        };
        match written {
            Ok(()) => self.files.write_failure_episode.mark_succeeded(),
            Err(failure) => {
                let error = &failure as &(dyn Error + 'static);
                if self.files.write_failure_episode.is_first_failure() {
                    tracing::warn!(
                        folder = %self.files.folder.display(),
                        error,
                        "a diagnostic record could not be written; records are lost until a write \
                         succeeds"
                    );
                } else {
                    tracing::debug!(
                        folder = %self.files.folder.display(),
                        error,
                        "a diagnostic record still could not be written; records are lost until a \
                         write succeeds"
                    );
                }
            }
        }
    }
}

impl DayFiles {
    fn write_line(&self, day: Date, line: &[u8]) -> io::Result<()> {
        self.write_line_through(day, line, <File as Write>::write_all)
    }

    // Appends `line` to `day`'s file through `write`. A failed write cuts the file back to its
    // length before it and closes it, so no part of the line stays for the next to join; a failed
    // cut rides beside the write's failure.
    fn write_line_through(
        &self,
        day: Date,
        line: &[u8],
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut open_day = lock(&self.open_day);
        let mut open = match open_day.take() {
            Some(open) if open.day == day => open,
            _ => OpenDay::start(&self.data, &self.folder, day)?,
        };
        open.verify()?;
        let length = open.original.metadata()?.len();
        let Err(failure) = write(&mut open.writer, line) else {
            *open_day = Some(open);
            return Ok(());
        };
        let cut = open.verify().and_then(|()| open.original.set_len(length));
        match cut {
            Ok(_cut) => Err(failure),
            Err(cut_failure) => Err(io::Error::new(
                failure.kind(),
                CleanupFailures::new(failure, vec![cut_failure], "a diagnostic record's write"),
            )),
        }
    }
}

impl OpenDay {
    fn start(data: &RemovalRoot, path: &Path, day: Date) -> io::Result<Self> {
        let folder = data.ensure_diagnostic_folder(path)?;
        let name = PathBuf::from(day_file_name(day));
        let original = folder
            .held()?
            .open_log_file(path, &name, true)?
            .ok_or(io::ErrorKind::NotFound)?;
        let writer = folder.held()?.open_log_append(path, &name, &original)?;
        Ok(Self {
            day,
            folder,
            name,
            original,
            writer,
        })
    }

    fn verify(&self) -> io::Result<()> {
        self.folder
            .held()?
            .verify_log_file(self.folder.path(), &self.name, &self.original)
    }
}

fn day_file_name(day: Date) -> String {
    format!("{day}.ndjson")
}

/// Only a file named by the bucket for an earlier local day can expire.
pub(super) fn is_past_day_file(name: &str, today: Date) -> bool {
    name.strip_suffix(".ndjson")
        .and_then(|day| day.parse::<Date>().ok())
        .is_some_and(|day| day < today && name == day_file_name(day))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{self, Write as _};

    use jiff::civil::date;
    use sidekicks_store::data_folder::removal::RemovalRoot;

    use super::DailyFileBucket;

    // A write the disk refuses partway: half the line, then a failure.
    fn write_half_then_fail(file: &mut File, line: &[u8]) -> io::Result<()> {
        file.write_all(&line[..line.len() / 2])?;
        Err(io::Error::from(io::ErrorKind::StorageFull))
    }

    // A line whose write fails halfway leaves none of itself in the day's file, so the next
    // record's line parses whole. Killed by a failed write that keeps its part of the line.
    #[test]
    fn a_line_whose_write_fails_halfway_leaves_none_of_itself() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let data = RemovalRoot::open(scratch.path()).expect("the data folder opens");
        let bucket = DailyFileBucket::new(&data, scratch.path().join("bucket"));
        let day = date(2026, 10, 23);
        bucket
            .files
            .write_line(day, b"{\"record\":1}\n")
            .expect("the first line is written");

        bucket
            .files
            .write_line_through(day, b"{\"record\":2}\n", write_half_then_fail)
            .expect_err("the second line's write fails");
        bucket
            .files
            .write_line(day, b"{\"record\":3}\n")
            .expect("the third line is written");

        let text = fs::read_to_string(scratch.path().join("bucket/2026-10-23.ndjson"))
            .expect("the day's file reads");
        let records: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line parses"))
            .collect();
        assert_eq!(
            records,
            [
                serde_json::json!({"record": 1}),
                serde_json::json!({"record": 3})
            ]
        );
    }
}

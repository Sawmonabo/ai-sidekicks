//! The diagnostic-log expiry: each pass deletes whole every diagnostic file last written longer ago
//! than the bound, so a file is kept as long as its newest line is young enough. It covers the
//! daemon's service log files and each provider service's log and kept tail in `logs/`, every
//! diagnostic bucket, the crash dumps and crash reports.

use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_platforms::atomic_write_target_of;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::service_log::{
    SERVICE_LOG_CAP_BYTES, cap_provider_service_log, is_provider_service_log_file_name,
};
use sidekicks_std::missing_entry::{MissingEntry, is_gone};
use sidekicks_std::scheduler::ScheduledJobOutcome;
use sidekicks_std::scheduler::budget::{
    BudgetTerm, JobBudget, JobWorkload, MeteredJobOutcome, metered_job, run_blocking,
};
use sidekicks_store::data_folder::service_log_folder;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::crash::monitor::{CRASH_DUMPS_FOLDER_NAME, is_partial_dump_name};
use crate::daemon::service_log::{
    CRASH_REPORTS_FOLDER_NAME, ServiceLogFiles, is_service_log_file_name,
};
use crate::observability::diagnostic_buckets::recorders::diagnostic_bucket_folders;

/// The interval between scheduled checks of the app's diagnostic files.
pub(crate) const DIAGNOSTIC_LOG_EXPIRY_INTERVAL: Duration = Duration::from_hours(1);

const DAY: Duration = Duration::from_hours(24);

// What an expiry pass counts its work in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiagnosticExpiryWorkUnit {
    // Entries the expiry examined.
    EntriesExamined,
    // Files the expiry deleted.
    FilesDeleted,
}

// A pass's processor time: under 1 ms per entry examined and 5 ms per file deleted.
const DIAGNOSTIC_EXPIRY_BUDGET: JobBudget<DiagnosticExpiryWorkUnit> = JobBudget::new(&[
    BudgetTerm {
        figure: Duration::from_millis(1),
        per: 1,
        unit: DiagnosticExpiryWorkUnit::EntriesExamined,
    },
    BudgetTerm {
        figure: Duration::from_millis(5),
        per: 1,
        unit: DiagnosticExpiryWorkUnit::FilesDeleted,
    },
]);

/// Names, at each pass, the files the expiry leaves alone: the one the service log holds open and
/// each running provider service's log. Blocking. Fails when a running service's log cannot be
/// named, which leaves the pass deleting nothing.
pub(crate) type LiveDiagnosticFiles = Arc<dyn Fn() -> io::Result<Vec<PathBuf>> + Send + Sync>;

/// What the expiry job reads.
pub(crate) struct DiagnosticExpiryDeps {
    /// The data folder, holding the service's logs, the buckets and the crash files.
    pub(crate) data_folder: PathBuf,
    /// The files each pass leaves alone.
    pub(crate) live_files: LiveDiagnosticFiles,
    /// The configuration holding `Keep diagnostic logs for`, read at each pass.
    pub(crate) configuration: Arc<ConfigurationStore>,
}

// What a pass examined and deleted, in its budget's units.
#[derive(Default)]
struct ExpiryCount {
    examined: u64,
    deleted: u64,
}

/// The hourly expiry job, run every [`DIAGNOSTIC_LOG_EXPIRY_INTERVAL`] with
/// `Keep diagnostic logs for` as it stands at each pass and metered against its processor budget.
/// A pass that cannot name the running services' logs records the failure and deletes nothing.
pub(crate) fn diagnostic_expiry_job(
    deps: Arc<DiagnosticExpiryDeps>,
) -> impl FnMut(CancellationToken) -> BoxFuture<'static, ScheduledJobOutcome> + Send + 'static {
    metered_job(
        DIAGNOSTIC_EXPIRY_BUDGET,
        Box::new(move |_stop| run_expiry(Arc::clone(&deps)).boxed()),
    )
}

/// The files each pass leaves alone: the service log's live file and each running provider
/// service's log, read at each pass.
pub(crate) fn live_diagnostic_files(
    service_log: ServiceLogFiles,
    providers: Arc<ProviderRegistry>,
) -> LiveDiagnosticFiles {
    Arc::new(move || {
        let mut files = providers.running_service_log_files()?;
        files.extend(service_log.live_file());
        Ok(files)
    })
}

// One pass: every deletion runs on one blocking thread, metered, and only the cut of a running
// provider service's log runs after it.
async fn run_expiry(
    deps: Arc<DiagnosticExpiryDeps>,
) -> MeteredJobOutcome<DiagnosticExpiryWorkUnit> {
    let Some(cutoff) = cutoff(&deps.configuration) else {
        return Ok(None);
    };
    let live_files = Arc::clone(&deps.live_files);
    let logs_folder = service_log_folder(&deps.data_folder);
    let crash_folders = [
        deps.data_folder.join(CRASH_DUMPS_FOLDER_NAME),
        deps.data_folder.join(CRASH_REPORTS_FOLDER_NAME),
    ];
    let folders = diagnostic_bucket_folders(&deps.data_folder);
    let expired = run_blocking(move || {
        let mut count = ExpiryCount::default();
        // A pass that cannot name every live log deletes nothing, so no live log is expired.
        // Compared by name, so the folder may be spelled differently by the caller and the log.
        let live_file_names: Vec<OsString> = live_files()?
            .iter()
            .filter_map(|file| file.file_name().map(ToOwned::to_owned))
            .collect();
        let live_logs = expire_diagnostic_logs(&logs_folder, &live_file_names, cutoff, &mut count);
        for folder in &folders {
            expire_folder(folder, cutoff, &mut count, |_name| false);
        }
        // A partial dump and a write's temporary file are the crash pass's: it removes one no
        // writer holds, under its lock.
        for folder in &crash_folders {
            expire_folder(folder, cutoff, &mut count, |name| {
                is_partial_dump_name(name) || atomic_write_target_of(name).is_some()
            });
        }
        Ok::<_, io::Error>((count, live_logs))
    })
    .await;
    let (count, live_logs) = match expired {
        Ok(Ok(expired)) => expired,
        Ok(Err(failure)) => {
            tracing::error!(
                error = &failure as &(dyn Error + 'static),
                "the running provider services' logs could not be named, so the diagnostic logs' \
                 expiry deleted nothing"
            );
            return Ok(None);
        }
        Err(failure) => {
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                "the diagnostic logs' expiry did not finish"
            );
            return Ok(None);
        }
    };
    for path in live_logs {
        if let Err(failure) = cap_provider_service_log(&path, SERVICE_LOG_CAP_BYTES).await {
            tracing::warn!(
                file = %path.display(),
                error = &failure as &(dyn Error + 'static),
                "a running provider service's log could not be cut"
            );
        }
    }
    Ok(Some(count.workload()))
}

fn cutoff(configuration: &ConfigurationStore) -> Option<SystemTime> {
    let days = configuration
        .current()
        .retention
        .keep_diagnostic_logs_days
        .get();
    let keep = DAY.saturating_mul(u32::try_from(days).unwrap_or(u32::MAX));
    SystemTime::now().checked_sub(keep)
}

impl ExpiryCount {
    fn workload(&self) -> JobWorkload<DiagnosticExpiryWorkUnit> {
        let mut workload =
            JobWorkload::of(DiagnosticExpiryWorkUnit::EntriesExamined, self.examined);
        workload.add(DiagnosticExpiryWorkUnit::FilesDeleted, self.deleted);
        workload
    }
}

// Deletes each diagnostic log in `logs_folder` last written before `cutoff`, except those named in
// `live_file_names`, and answers the running provider services' logs among them for their cut. A
// missing folder or file is skipped, and any other failure is written to the service log.
fn expire_diagnostic_logs(
    logs_folder: &Path,
    live_file_names: &[OsString],
    cutoff: SystemTime,
    count: &mut ExpiryCount,
) -> Vec<PathBuf> {
    let names = match list_service_log_names(logs_folder).none_if_missing() {
        Ok(Some(names)) => names,
        Ok(None) => return Vec::new(),
        Err(failure) => {
            tracing::warn!(
                folder = %logs_folder.display(),
                error = &failure as &(dyn Error + 'static),
                "the diagnostic logs could not be listed"
            );
            return Vec::new();
        }
    };
    let mut live_logs = Vec::new();
    for name in names {
        count.examined += 1;
        let path = logs_folder.join(&name);
        if live_file_names.iter().any(|live| *live == *name) {
            if is_provider_service_log_file_name(&name) {
                live_logs.push(path);
            }
            continue;
        }
        // A file deleted since the listing is already gone.
        match delete_if_written_before(&path, cutoff).none_if_missing() {
            Ok(Some(true)) => count.deleted += 1,
            Ok(Some(false) | None) => {}
            Err(failure) => tracing::warn!(
                file = %path.display(),
                error = &failure as &(dyn Error + 'static),
                "a diagnostic log could not be expired"
            ),
        }
    }
    live_logs
}

fn list_service_log_names(logs_folder: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(logs_folder)? {
        // A name that is not UTF-8 is no diagnostic log's.
        if let Ok(name) = entry?.file_name().into_string()
            && (is_service_log_file_name(&name) || is_provider_service_log_file_name(&name))
        {
            names.push(name);
        }
    }
    Ok(names)
}

// Deletes the file at `path` when it is a plain file last written before `cutoff`; answers whether
// it did.
fn delete_if_written_before(path: &Path, cutoff: SystemTime) -> io::Result<bool> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_file() && metadata.modified()? < cutoff {
        std::fs::remove_file(path)?;
        return Ok(true);
    }
    Ok(false)
}

// Deletes every plain file anywhere under `folder` last written before `cutoff`, except one whose
// name `is_owned_elsewhere` takes, following no link and removing no folder. A missing folder or
// file is skipped, and any other failure is written to the service log.
fn expire_folder(
    folder: &Path,
    cutoff: SystemTime,
    count: &mut ExpiryCount,
    is_owned_elsewhere: impl Fn(&str) -> bool,
) {
    for entry in WalkDir::new(folder).follow_root_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(failure) => {
                // A folder that is not there, or an entry deleted since the listing, holds nothing.
                if !failure.io_error().is_some_and(is_gone) {
                    tracing::warn!(
                        folder = %folder.display(),
                        error = &failure as &(dyn Error + 'static),
                        "a diagnostic folder could not be listed"
                    );
                }
                continue;
            }
        };
        count.examined += 1;
        if !entry.file_type().is_file()
            || entry.file_name().to_str().is_some_and(&is_owned_elsewhere)
        {
            continue;
        }
        let path = entry.path();
        match delete_if_written_before(path, cutoff).none_if_missing() {
            Ok(Some(true)) => count.deleted += 1,
            Ok(Some(false) | None) => {}
            Err(failure) => tracing::warn!(
                file = %path.display(),
                error = &failure as &(dyn Error + 'static),
                "a diagnostic file could not be expired"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fs;
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use rusqlite::types::Value;
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::events::log_service::test_fixture::open_log;
    use tokio_util::sync::CancellationToken;

    use super::{DiagnosticExpiryDeps, diagnostic_expiry_job};
    use crate::daemon::configuration::{
        ConfigurationStore, DAEMON_CONFIGURATION_STATEMENT_CAPACITY,
    };
    use crate::daemon::crash::monitor::CRASH_DUMPS_FOLDER_NAME;
    use crate::daemon::schema::schema_parts;
    use crate::daemon::service_log::CRASH_REPORTS_FOLDER_NAME;
    use crate::observability::diagnostic_buckets::recorders::diagnostic_bucket_folders;

    // Past the default bound of seven days.
    const OLD: Duration = Duration::from_hours(24 * 8);

    const NEW: Duration = Duration::from_hours(1);

    // Writes a file at `path` last written `age` ago.
    fn write_aged(path: &Path, age: Duration) {
        fs::create_dir_all(path.parent().expect("the file has a folder")).expect("folder made");
        fs::write(path, "line\n").expect("the file is written");
        fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now() - age))
            .expect("the file's time is set");
    }

    // A pass expires old service logs, buckets and finished crash files. It preserves
    // unrelated files, active writes and every file in a registered account.
    #[tokio::test]
    async fn a_pass_expires_owned_diagnostics_and_preserves_account_files() {
        let database = TestDatabase::new(schema_parts());
        let log = open_log(&database, None).await;
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            DAEMON_CONFIGURATION_STATEMENT_CAPACITY,
        ));
        let configuration = Arc::new(
            ConfigurationStore::open(Arc::clone(&log.writer), Arc::clone(&reads))
                .await
                .expect("the configuration store opens"),
        );
        let data_folder = tempfile::tempdir().expect("the data folder is made");
        let data = data_folder.path();
        let logs = data.join("logs");
        let mut expired = vec![
            logs.join("service-2026-10-01T00-00-00-000.log"),
            data.join(CRASH_DUMPS_FOLDER_NAME).join("crash.dmp"),
            data.join(CRASH_REPORTS_FOLDER_NAME).join("crash.json"),
        ];
        let mut kept_old = vec![
            logs.join("notes.txt"),
            data.join(CRASH_DUMPS_FOLDER_NAME).join("crash.dmp.partial"),
            data.join(CRASH_REPORTS_FOLDER_NAME)
                .join("x.json.a1b2c3.tmp"),
        ];
        let mut kept_new = vec![logs.join("service-2026-10-20T00-00-00-000.log")];
        for bucket in diagnostic_bucket_folders(data) {
            expired.push(bucket.join("2026-10-01.ndjson"));
            kept_new.push(bucket.join("2026-10-21.ndjson"));
        }
        let homes: Vec<tempfile::TempDir> = STAND_IN_PROVIDERS
            .iter()
            .map(|_| tempfile::tempdir().expect("an account home is made"))
            .collect();
        for ((descriptor, home), logs) in STAND_IN_PROVIDERS.iter().zip(&homes).zip(["logs", "log"])
        {
            let home = home.path();
            log.writer
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(
                        "INSERT INTO provider_accounts (account_id, provider, \
                         credential_home_path, billing_mode, created_at, updated_at) \
                         VALUES (?1, ?2, ?3, 'unknown', '2026-10-01T00:00:00Z', \
                         '2026-10-01T00:00:00Z')",
                    ),
                    bindings: StatementBindings::Positional(vec![
                        Value::Text(format!("account-{}", descriptor.id)),
                        Value::Text(descriptor.id.to_owned()),
                        Value::Text(home.display().to_string()),
                    ]),
                    expected_row_count: Some(1),
                }])
                .await
                .expect("the account is written");
            kept_old.push(home.join("session.jsonl"));
            kept_old.push(home.join("projects").join("project").join("session.jsonl"));
            let folder = home.join(logs);
            kept_old.push(folder.join("old").join("diagnostic"));
            kept_new.push(folder.join("fresh"));
        }
        for path in expired.iter().chain(&kept_old) {
            write_aged(path, OLD);
        }
        for path in &kept_new {
            write_aged(path, NEW);
        }

        let mut job = diagnostic_expiry_job(Arc::new(DiagnosticExpiryDeps {
            data_folder: data.to_path_buf(),
            live_files: Arc::new(|| Ok(Vec::new())),
            configuration,
        }));
        job(CancellationToken::new())
            .await
            .expect("the pass never fails");

        for path in &expired {
            assert!(!path.exists(), "{} is past the bound", path.display());
        }
        kept_old.append(&mut kept_new);
        for path in &kept_old {
            assert!(path.exists(), "{} is kept", path.display());
        }
    }

    // The app leaves the switching service's own logs and sessions in place.
    #[tokio::test]
    async fn a_pass_preserves_each_switching_home() {
        let database = TestDatabase::new(schema_parts());
        let log = open_log(&database, None).await;
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            DAEMON_CONFIGURATION_STATEMENT_CAPACITY,
        ));
        let configuration = Arc::new(
            ConfigurationStore::open(Arc::clone(&log.writer), Arc::clone(&reads))
                .await
                .expect("the configuration store opens"),
        );
        let data_folder = tempfile::tempdir().expect("the data folder is made");
        let data = data_folder.path();
        let mut kept = Vec::new();
        for folder in STAND_IN_PROVIDERS
            .iter()
            .filter_map(|descriptor| descriptor.switching_home_folder)
        {
            let home = data.join(folder);
            kept.push((home.join("sessions/session.jsonl"), OLD));
            kept.push((home.join("log/old/diagnostic"), OLD));
            kept.push((home.join("log/fresh"), NEW));
        }
        assert!(!kept.is_empty(), "a provider keeps a switching home");
        for (path, age) in &kept {
            write_aged(path, *age);
        }

        let mut job = diagnostic_expiry_job(Arc::new(DiagnosticExpiryDeps {
            data_folder: data.to_path_buf(),
            live_files: Arc::new(|| Ok(Vec::new())),
            configuration,
        }));
        job(CancellationToken::new())
            .await
            .expect("the pass never fails");

        for (path, _) in &kept {
            assert!(path.exists(), "{} is kept", path.display());
        }
    }

    // A pass that cannot name the running services' logs deletes nothing, since it may not know
    // which log is still written. Killed by passing over the failed listing as no live log.
    #[tokio::test]
    async fn a_pass_that_cannot_name_the_live_logs_deletes_nothing() {
        let database = TestDatabase::new(schema_parts());
        let log = open_log(&database, None).await;
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            DAEMON_CONFIGURATION_STATEMENT_CAPACITY,
        ));
        let configuration = Arc::new(
            ConfigurationStore::open(Arc::clone(&log.writer), Arc::clone(&reads))
                .await
                .expect("the configuration store opens"),
        );
        let data_folder = tempfile::tempdir().expect("the data folder is made");
        let data = data_folder.path();
        let old = [
            data.join("logs").join("codex-service-home.log"),
            data.join("logs")
                .join("service-2026-10-01T00-00-00-000.log"),
            data.join(CRASH_DUMPS_FOLDER_NAME).join("crash.dmp"),
        ];
        for path in &old {
            write_aged(path, OLD);
        }

        let mut job = diagnostic_expiry_job(Arc::new(DiagnosticExpiryDeps {
            data_folder: data.to_path_buf(),
            live_files: Arc::new(|| Err(io::Error::other("the records cannot be listed"))),
            configuration,
        }));
        job(CancellationToken::new())
            .await
            .expect("the pass never fails");

        for path in &old {
            assert!(path.exists(), "{} is kept", path.display());
        }
    }
}

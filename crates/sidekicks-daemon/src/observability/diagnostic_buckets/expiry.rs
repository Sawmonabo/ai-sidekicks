//! Hourly expiry of diagnostics written by the app. Only recognized files are eligible,
//! even if a provider redirects its own data into one of these folders. Active service
//! logs keep their writers and the size cap still applies to captured service output.
//! Each pass is metered against its processor budget.

use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use jiff::Zoned;
use sidekicks_platforms::StageSelection;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::service_log::{
    RunningServiceLog, SERVICE_LOG_CAP_BYTES, cap_provider_service_log,
    is_provider_service_log_file_name, with_provider_service_log,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::ScheduledJobOutcome;
use sidekicks_std::scheduler::budget::{
    BudgetTerm, JobBudget, JobWorkload, MeteredJobOutcome, metered_job, run_blocking,
};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::service_log_folder;
use tokio_util::sync::CancellationToken;

use super::daily_file::is_past_day_file;
use super::files::DiagnosticFolder;
use super::recorders::diagnostic_bucket_folders;
use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::crash::reports::files::{DumpWriter, is_crash_report_file};
use crate::daemon::service_log::{
    CRASH_REPORTS_FOLDER_NAME, ServiceLogFiles, is_service_log_file_name,
};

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
pub(crate) type LiveDiagnosticFiles =
    Arc<dyn Fn() -> io::Result<Vec<RunningServiceLog>> + Send + Sync>;

/// What the expiry job reads.
pub(crate) struct DiagnosticExpiryDeps {
    /// The data folder, holding the service's logs, the buckets and the crash files.
    pub(crate) data_folder: RemovalRoot,
    /// The files each pass leaves alone.
    pub(crate) live_files: LiveDiagnosticFiles,
    /// The configuration holding `Keep diagnostic logs for`, read at each pass.
    pub(crate) configuration: Arc<ConfigurationStore>,
}

// The same cutoff for every folder and the scheduler's stop signal, including
// when a blocking operation outlives the task that started it.
struct ExpiryPass {
    cutoff: SystemTime,
    stop: CancellationToken,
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
        Box::new(move |stop| run_expiry(Arc::clone(&deps), stop).boxed()),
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
        files.extend(service_log.live_file().map(RunningServiceLog::recorded));
        Ok(files)
    })
}

// One pass on a metered blocking thread, including the size cap for live captures.
async fn run_expiry(
    deps: Arc<DiagnosticExpiryDeps>,
    stop: CancellationToken,
) -> MeteredJobOutcome<DiagnosticExpiryWorkUnit> {
    let Some(cutoff) = cutoff(&deps.configuration) else {
        return Ok(None);
    };
    let expired = run_blocking(move || {
        let mut count = ExpiryCount::default();
        if stop.is_cancelled() {
            return Ok(count);
        }
        let pass = ExpiryPass { cutoff, stop };
        // Require a full inventory before any deletion. Recheck it at each log removal.
        let live = (deps.live_files)()?;
        let data = &deps.data_folder;
        let logs = service_log_folder(data.path());
        expire_files(
            data,
            &logs,
            &pass,
            &mut count,
            Some(&deps.live_files),
            Some(StageSelection::Private),
            |name| {
                is_provider_service_log_file_name(name)
                    || (is_service_log_file_name(name) && !is_live(&live, name))
            },
        );

        let today = Zoned::now().date();
        for path in diagnostic_bucket_folders(data.path()) {
            expire_files(
                data,
                &path,
                &pass,
                &mut count,
                None,
                Some(StageSelection::Retirements),
                |name| is_past_day_file(name, today),
            );
        }
        expire_files(
            data,
            &data.path().join(CRASH_REPORTS_FOLDER_NAME),
            &pass,
            &mut count,
            None,
            None,
            is_crash_report_file,
        );
        // The crash pass owns partial writes and cleans up orphaned panic records.
        for (path, writer) in DumpWriter::locations(data.path()) {
            expire_files(data, &path, &pass, &mut count, None, None, |name| {
                writer.owns(name)
            });
        }
        Ok::<_, io::Error>(count)
    })
    .await;
    let count = match expired {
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

// Compare direct names so different spellings of the data folder still protect the log.
fn is_live(files: &[RunningServiceLog], name: &str) -> bool {
    files.iter().any(|log| log.names(name.as_ref()))
}

// Pass over entries outside the writer's naming rule or whose identity cannot be verified.
fn expire_files(
    data: &RemovalRoot,
    path: &Path,
    pass: &ExpiryPass,
    count: &mut ExpiryCount,
    live_files: Option<&LiveDiagnosticFiles>,
    stages: Option<StageSelection<'_>>,
    is_owned: impl Fn(&str) -> bool,
) {
    if pass.stop.is_cancelled() {
        return;
    }
    let entries = DiagnosticFolder::open(data, path).and_then(|folder| {
        folder
            .map(|folder| Ok((folder.names()?, folder)))
            .transpose()
    });
    let (names, folder) = match entries {
        Ok(Some(entries)) => entries,
        Ok(None) => return,
        Err(failure) => {
            tracing::warn!(
                path = %path.display(),
                error = &failure as &(dyn Error + 'static),
                "a diagnostic folder could not be listed"
            );
            return;
        }
    };
    for name in names {
        if pass.stop.is_cancelled() {
            return;
        }
        count.examined += 1;
        let name = match name {
            Ok(name) => name,
            Err(failure) => {
                tracing::warn!(
                    path = %path.display(),
                    error = &failure as &(dyn Error + 'static),
                    "a diagnostic entry could not be listed"
                );
                continue;
            }
        };
        // Crash folders have their own pass. Only the service log folder
        // reserves private writes. Daily buckets own retirements alone.
        let result = if let Some(stages) = stages.filter(|stages| stages.recognizes(&name)) {
            let clean = || {
                if pass.stop.is_cancelled() {
                    return Ok(false);
                }
                folder
                    .held()?
                    .remove_idle_stage(path, Path::new(&name), stages, |_, _| {
                        folder.held()?;
                        Ok(!pass.stop.is_cancelled())
                    })
            };
            if live_files.is_some() {
                with_provider_service_log(clean)
            } else {
                clean()
            }
        } else if is_owned(&name) {
            expire_file(&folder, &name, pass, live_files)
        } else {
            continue;
        };
        if pass.stop.is_cancelled() {
            return;
        }
        // Only the child may disappear. A missing ancestor is a failure.
        match result.none_if_missing().and_then(|removed| {
            folder.held()?;
            Ok(removed)
        }) {
            Ok(Some(true)) => count.deleted += 1,
            Ok(Some(false) | None) => {}
            Err(failure) => tracing::warn!(
                file = %path.join(name).display(),
                error = &failure as &(dyn Error + 'static),
                "a diagnostic file could not be expired or trimmed"
            ),
        }
    }
}

fn expire_file(
    folder: &DiagnosticFolder,
    name: &str,
    pass: &ExpiryPass,
    live_files: Option<&LiveDiagnosticFiles>,
) -> io::Result<bool> {
    let Some(selected) = folder.select(name)? else {
        return Ok(false);
    };
    let expired = selected.file.metadata()?.modified()? < pass.cutoff;
    let Some(read_live) = live_files else {
        if !expired || !selected.lock_if_idle()? {
            return Ok(false);
        }
        return folder.remove_while(&selected, || Ok(!pass.stop.is_cancelled()));
    };
    // Provider writers reuse names. Hold the same guard as open, cut and tail
    // save from the live registry read through mutation of the original entry.
    if is_provider_service_log_file_name(name) {
        if !expired && selected.facts.size <= SERVICE_LOG_CAP_BYTES {
            return Ok(false);
        }
        return with_provider_service_log(|| {
            if pass.stop.is_cancelled() {
                return Ok(false);
            }
            let live = read_live()?;
            if pass.stop.is_cancelled() {
                return Ok(false);
            }
            if is_live(&live, name) {
                cap_provider_service_log(
                    folder.held()?,
                    &folder.path().join(name),
                    &selected.file,
                    &live,
                    SERVICE_LOG_CAP_BYTES,
                    || {
                        folder.held()?;
                        if pass.stop.is_cancelled() {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        Ok(())
                    },
                )?;
                return Ok(false);
            }
            if !expired {
                return Ok(false);
            }
            folder.remove_while(&selected, || Ok(!pass.stop.is_cancelled()))
        });
    }
    if !expired {
        return Ok(false);
    }
    // The daemon rotates to a fresh file. Check the name under its writer
    // lock at the point of removal.
    folder.remove_while(&selected, || {
        Ok(!is_live(&read_live()?, name) && !pass.stop.is_cancelled())
    })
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
    use sidekicks_store::data_folder::removal::RemovalRoot;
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
            data.join(CRASH_DUMPS_FOLDER_NAME)
                .join("0199f3a1-7c2e-7b44-9a51-3f0e6d2c8b01.dmp"),
            data.join(CRASH_REPORTS_FOLDER_NAME)
                .join("0199f3a1-7c2e-7b44-9a51-3f0e6d2c8b01.json"),
        ];
        let mut kept_old = vec![
            logs.join("notes.txt"),
            data.join(CRASH_DUMPS_FOLDER_NAME)
                .join("0199f3a1-7c2e-7b44-9a51-3f0e6d2c8b01.dmp.partial"),
            data.join(CRASH_REPORTS_FOLDER_NAME)
                .join("0199f3a1-7c2e-7b44-9a51-3f0e6d2c8b01.json.a1b2c3.tmp"),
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
            data_folder: RemovalRoot::open(data).expect("the data folder opens"),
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
            data_folder: RemovalRoot::open(data).expect("the data folder opens"),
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
            data.join(CRASH_DUMPS_FOLDER_NAME)
                .join("0199f3a1-7c2e-7b44-9a51-3f0e6d2c8b01.dmp"),
        ];
        for path in &old {
            write_aged(path, OLD);
        }

        let mut job = diagnostic_expiry_job(Arc::new(DiagnosticExpiryDeps {
            data_folder: RemovalRoot::open(data).expect("the data folder opens"),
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

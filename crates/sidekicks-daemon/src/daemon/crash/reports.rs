//! The crash report builder: each finished dump in the crash dumps folder, the service's and the
//! app's alike, becomes a report of the crashing thread's stack as module file names and offsets,
//! with no symbols read, then the dump is deleted, so the dump never outlives its report. A panic's
//! message and place join the report built from its crash, each path in them cut to its file name,
//! each credential scrubbed and each id hashed with a key this install keeps, so a forwarded report
//! names no folder, no secret and no id anyone could confirm. A dump still being written, the
//! monitor's or Crashpad's in its `new` folder, is passed over, and so is a finished dump its
//! monitor still holds locked, until the next pass. A dump that cannot be read safely stays
//! for another pass. A dump read but rejected by the parser is logged and deleted.
//! Every pass also deletes what a write cut short left: a partial
//! dump no monitor holds locked while writing it, a panic record with neither its dump nor such a
//! partial dump in the dumps folder, a panic record's temporary file whose partial dump no monitor
//! holds, and a temporary file of the key, of a report or of a panic hook's record that no write
//! holds. A file the pass cannot remove is named beside the pass's result and the pass runs on.
//! While `Keep crash reports` is off, no report is built and every dump, report and panic record
//! goes. Each pass is metered against its processor budget.

use std::error::Error;
use std::io;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use minidump::system_info::Os;
use minidump::{Minidump, MinidumpCrashpadInfo, Module as _};
use minidump_processor::ProcessState;
use minidump_unwind::MultiSymbolProvider;
use regex::{Captures, Regex};
use sidekicks_contracts::daemon::status::{
    CRASH_REPORT_STACK_MAX_FRAMES, CrashModuleFileName, CrashPanic, CrashReport, CrashStackFrame,
    DAEMON_STATUS_TEXT_MAX_LEN,
};
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_ipc::redaction::{
    DRIVE_PATH, UNC_PATH, UNIX_PATH, scrub_credentials, strip_url_queries,
};
use sidekicks_platforms::{ConditionalWrite, write_file_atomically_while};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::scheduler::ScheduledJobOutcome;
use sidekicks_std::scheduler::budget::{
    BudgetTerm, JobBudget, JobWorkload, MeteredJobOutcome, metered_job, run_blocking,
};
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::stored_column::StoredJsonFault;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::daemon::crash::monitor::PanicRecord;
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::service_log::CRASH_REPORTS_FOLDER_NAME;
use crate::observability::diagnostic_buckets::files::{DiagnosticFile, DiagnosticFolder};

pub(crate) mod files;

/// The key the ids in reports are hashed with, in the data folder, readable by the person alone.
pub(crate) const REPORT_KEY_FILE_NAME: &str = "crash-report.key";
const REPORT_KEY_LENGTH: usize = 32;

// Six bounded text fields plus a module per frame. A JSON escape takes at most
// six bytes per character. Allow 64 bytes per frame for the keys and offset,
// and 512 for the timestamp and the rest of the compact JSON structure.
const REPORT_MAX_BYTES: usize =
    (CRASH_REPORT_STACK_MAX_FRAMES + 6) * DAEMON_STATUS_TEXT_MAX_LEN * 6
        + CRASH_REPORT_STACK_MAX_FRAMES * 64
        + 512;

// The annotation Crashpad records a process's type under, and the type of a dump without it, the
// service's own.
const PROCESS_TYPE_ANNOTATION: &str = "ptype";
const SERVICE_PROCESS_TYPE: &str = "service";

// The annotation Crashpad records the crashed app's own version under; a dump without it, the
// service's, takes the version the pass is given.
const APP_VERSION_ANNOTATION: &str = "_version";

// What a crash pass counts its work in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrashReportWorkUnit {
    // Bytes of the crash dump a report was built from.
    DumpBytes,
}

// One processor budget unit. Larger inputs use private file-backed storage.
const DUMP_WORK_UNIT_BYTES: usize = 64 * 1024 * 1024;

// A build's processor time: under 2 s per 64 MiB of dump.
const CRASH_REPORT_BUDGET: JobBudget<CrashReportWorkUnit> = JobBudget::new(&[BudgetTerm {
    figure: Duration::from_secs(2),
    per: DUMP_WORK_UNIT_BYTES as u64,
    unit: CrashReportWorkUnit::DumpBytes,
}]);

// The hex digits of a hashed id a report keeps.
const HASHED_ID_LENGTH: usize = 32;

// Any UUID, in either case; a session id is one.
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .expect("the UUID pattern is a valid regex")
});

/// What a pass reads and writes.
pub(crate) struct CrashReportDeps {
    /// The data folder, which holds the dumps, the reports and the key.
    pub(crate) data_folder: RemovalRoot,
    /// The settings file holding `Keep crash reports`.
    pub(crate) settings: Arc<MachineSettingsFile>,
    /// The app's version, recorded in each report whose dump does not name its own.
    pub(crate) app_version: String,
    /// The service's version, recorded in each report.
    pub(crate) service_version: String,
}

/// What one pass did.
#[derive(Debug, Default)]
pub(crate) struct CrashReportPass {
    /// The reports built.
    pub(crate) built: usize,
    /// The dumps rejected by the parser.
    pub(crate) failed: usize,
    /// The bytes submitted to the parser, including reports that could not be published.
    pub(crate) dump_bytes: u64,
    /// The first file failure and any others the pass encountered while continuing.
    pub(crate) file_failures: Option<CleanupFailures<io::Error>>,
}

// A change of retention mode ends the current work. The child token also
// interrupts blocking snapshot copies without cancelling the scheduler job.
#[derive(Clone)]
struct PassControl {
    keep: bool,
    settings: watch::Receiver<MachineSettings>,
    stop: CancellationToken,
}

impl PassControl {
    fn current(&self) -> bool {
        self.permission().is_some()
    }

    // Hold this reading only for the final synchronous rename or removal.
    fn permission(&self) -> Option<watch::Ref<'_, MachineSettings>> {
        let settings = self.settings.borrow();
        (settings.keep_crash_reports == self.keep && !self.stop.is_cancelled()).then_some(settings)
    }

    fn remove(&self, folder: &DiagnosticFolder, file: &DiagnosticFile) -> io::Result<bool> {
        let mut permission = None;
        folder.remove_while(file, || {
            permission = self.permission();
            Ok(permission.is_some())
        })
    }
}

/// Why a dump did not build.
#[derive(Debug, thiserror::Error)]
enum DumpBuildError {
    /// The dump does not read.
    #[error("the crash dump does not read")]
    Read(#[source] minidump::Error),
    /// The dump's threads did not process.
    #[error("the crash dump does not process")]
    Process(#[source] minidump_processor::ProcessError),
    /// The dump names no crashing thread, as a cut-short dump does.
    #[error("the crash dump names no crashing thread")]
    NoCrashingThread,
    /// The accompanying record could not be opened or read.
    #[error("the crash dump's panic record does not read")]
    PanicRead(#[source] io::Error),
    /// The panic record beside it is not a panic record.
    #[error("the panic record beside the crash dump does not parse")]
    Panic(#[source] StoredJsonFault),
}

/// The body of the pass the daemon's start schedules, metered against its processor budget:
/// builds every finished dump's report, or, while `Keep crash reports` is off, deletes every dump,
/// report and panic record. Fails if the settings or key is unavailable.
pub(crate) fn crash_report_job(
    deps: Arc<CrashReportDeps>,
) -> impl FnMut(CancellationToken) -> BoxFuture<'static, ScheduledJobOutcome> + Send + 'static {
    metered_job(
        CRASH_REPORT_BUDGET,
        Box::new(move |stop| {
            let deps = Arc::clone(&deps);
            async move { run_crash_report_pass(&deps, &stop).await }.boxed()
        }),
    )
}

/// Process independent files even if one publication fails. If the person
/// turns reporting off mid-pass, use the same cleanup once while still off.
/// Fails if the saved and live settings disagree about retention, the settings
/// or key is unavailable, or a blocking task fails.
pub(crate) async fn build_crash_reports(
    deps: &CrashReportDeps,
    stop: &CancellationToken,
) -> Result<CrashReportPass, Box<dyn Error + Send + Sync>> {
    // Subscribe before reading the file. An existing watch only has the last
    // announced value and cannot establish that the file is still readable.
    let mut settings = deps.settings.watch().await?;
    let keep = deps.settings.read().await?.settings.keep_crash_reports;
    if settings.borrow().keep_crash_reports != keep {
        return Err("the saved and live settings disagree about keeping crash reports".into());
    }
    let control = PassControl {
        keep,
        settings: settings.clone(),
        stop: stop.child_token(),
    };
    let _cancel_on_drop = control.stop.drop_guard_ref();
    let mut pass = CrashReportPass::default();
    let mut failures = Vec::new();
    let result = {
        let work = process_files(deps, &control, &mut pass, &mut failures);
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => result,
            () = async {
                drop(settings.wait_for(|s| s.keep_crash_reports != keep).await);
            } => {
                control.stop.cancel();
                // Join the current operation before starting any cleanup.
                work.await
            }
        }
    };
    let turned_off = keep && !stop.is_cancelled() && !settings.borrow().keep_crash_reports;
    if turned_off {
        let cleanup = PassControl {
            keep: false,
            settings,
            stop: stop.child_token(),
        };
        let _cancel_cleanup = cleanup.stop.drop_guard_ref();
        process_files(deps, &cleanup, &mut pass, &mut failures).await?;
    }
    result?;
    pass.file_failures = file_failures_of(failures);
    Ok(pass)
}

async fn process_files(
    deps: &CrashReportDeps,
    control: &PassControl,
    pass: &mut CrashReportPass,
    failures: &mut Vec<io::Error>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let data = deps.data_folder.clone();
    let scan = control.clone();
    let (candidates, listing_failures) = run_blocking(move || {
        let mut failures = Vec::new();
        let candidates = files::collect(&data, &scan, &mut failures);
        (candidates, failures)
    })
    .await?;
    failures.extend(listing_failures);
    let mut report_key = None;
    for candidate in candidates {
        if !control.current() {
            break;
        }
        let dump = match run_blocking(move || candidate.select()).await? {
            Ok(Some(dump)) => dump,
            Ok(None) => continue,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        if !control.current() {
            break;
        }
        if !control.keep {
            let cleanup = control.clone();
            failures.extend(run_blocking(move || dump.remove(&cleanup)).await?.err());
            continue;
        }
        let key = if let Some(key) = report_key {
            key
        } else {
            let data = deps.data_folder.clone();
            let key = run_blocking(move || read_or_make_key(&data)).await??;
            report_key = Some(key);
            key
        };
        if !control.current() {
            break;
        }
        let data = deps.data_folder.clone();
        let cancelled = control.stop.clone();
        let (dump, contents) = run_blocking(move || {
            let contents = dump
                .read(&data, &cancelled)
                .map(|bytes| (bytes, dump.record()));
            (dump, contents)
        })
        .await?;
        if !control.current() {
            break;
        }
        let (bytes, panic) = match contents {
            Ok(contents) => contents,
            Err(error) => {
                tracing::warn!(
                    dump = %dump.file.name,
                    error = &error as &(dyn Error + 'static),
                    "the crash dump could not be read safely and is kept for a later pass"
                );
                continue;
            }
        };
        pass.dump_bytes = pass.dump_bytes.saturating_add(dump.file.facts.size);
        let report = control
            .stop
            .run_until_cancelled(build_report(bytes.as_ref(), panic, &key, deps))
            .await;
        drop(bytes);
        if !control.current() {
            break;
        }
        let dump = match report {
            Some(Ok(report)) => {
                let data = deps.data_folder.clone();
                let publication = control.clone();
                let (dump, published) = run_blocking(move || {
                    let published = publish_report(&data, &dump, &report, &publication);
                    (dump, published)
                })
                .await?;
                match published {
                    Ok(true) => pass.built += 1,
                    Ok(false) => break,
                    Err(error) => {
                        failures.push(error);
                        continue;
                    }
                }
                dump
            }
            Some(Err(failure)) => {
                tracing::warn!(
                    dump = %dump.file.name,
                    error = &failure as &(dyn Error + 'static),
                    "the crash dump did not build into a report"
                );
                pass.failed += 1;
                dump
            }
            None => break,
        };
        let cleanup = control.clone();
        failures.extend(run_blocking(move || dump.remove(&cleanup)).await?.err());
    }
    Ok(())
}

// Never remove the input on a publication conflict. Keep the latest settings
// reading through the final rename, after the staged file has been flushed.
fn publish_report(
    data: &RemovalRoot,
    dump: &files::Dump,
    report: &CrashReport,
    control: &PassControl,
) -> io::Result<bool> {
    if !control.current() {
        return Ok(false);
    }
    let bytes = serde_json::to_vec(report)?;
    let folder = data.ensure_private_folder(&data.path().join(CRASH_REPORTS_FOLDER_NAME))?;
    let name = dump.report_name();
    let prior = folder.held()?.open_isolated_file(folder.path(), &name)?;
    let mut permission = None;
    let mut verified = Ok(());
    let published = write_file_atomically_while(
        &folder.path().join(name),
        &bytes,
        folder.held()?,
        ConditionalWrite::Private(prior.as_ref().map(|(file, _)| file)),
        || {
            folder.verify()?;
            Ok(control.current())
        },
        |_| {
            verified = folder.verify();
            if verified.is_err() {
                return false;
            }
            permission = control.permission();
            permission.is_some()
        },
    )
    .map_err(io::Error::other)?;
    drop(permission);
    verified?;
    if published.is_some() {
        Ok(true)
    } else if control.current() {
        Err(io::ErrorKind::AlreadyExists.into())
    } else {
        Ok(false)
    }
}

/// The crash reports in the data folder `data_folder`, newest first; a report that does not read
/// is named in the service log and passed over. Fails when the folder does not list.
pub(crate) fn read_crash_reports(data_folder: &RemovalRoot) -> io::Result<Vec<CrashReport>> {
    let path = data_folder.path().join(CRASH_REPORTS_FOLDER_NAME);
    let Some(folder) = DiagnosticFolder::open(data_folder, &path)? else {
        return Ok(Vec::new());
    };
    let mut reports = Vec::new();
    for name in folder.names()? {
        let name = name?;
        if !files::is_report(&name) {
            continue;
        }
        let read = folder.select(&name).and_then(|selected| {
            let Some(report) = selected else {
                return Ok(None);
            };
            serde_json::from_slice::<CrashReport>(&report.read(REPORT_MAX_BYTES)?)
                .map(Some)
                .map_err(StoredJsonFault::from)
                .map_err(io::Error::other)
        });
        match read {
            Ok(Some(report)) => reports.push(report),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                report = %name,
                error = &error as &(dyn Error + 'static),
                "the crash report does not read and is passed over"
            ),
        }
    }
    folder.held()?;
    reports.sort_by(|left, right| {
        right
            .crashed_at
            .unix_millisecond()
            .cmp(&left.crashed_at.unix_millisecond())
    });
    Ok(reports)
}

// The pass's file failures as one, the first carrying the rest; `None` for none.
fn file_failures_of(failures: Vec<io::Error>) -> Option<CleanupFailures<io::Error>> {
    let mut failures = failures.into_iter();
    let first = failures.next()?;
    Some(CleanupFailures::new(
        first,
        failures.collect(),
        "the crash pass's file operations",
    ))
}

// Charge the work of parsing a dump even when its destination was unavailable.
async fn run_crash_report_pass(
    deps: &CrashReportDeps,
    stop: &CancellationToken,
) -> MeteredJobOutcome<CrashReportWorkUnit> {
    let pass = build_crash_reports(deps, stop).await?;
    if let Some(failures) = &pass.file_failures {
        tracing::warn!(
            error = failures as &(dyn Error + 'static),
            "the crash pass could not process every file"
        );
    }
    if pass.built == 0 && pass.failed == 0 && pass.dump_bytes == 0 {
        return Ok(None);
    }
    tracing::info!(
        built = pass.built,
        failed = pass.failed,
        "the crash pass processed the dumps"
    );
    Ok(Some(JobWorkload::of(
        CrashReportWorkUnit::DumpBytes,
        pass.dump_bytes,
    )))
}

// The install's key, made once with random bytes.
fn read_or_make_key(data_folder: &RemovalRoot) -> io::Result<[u8; REPORT_KEY_LENGTH]> {
    if let Some(key) = read_key(data_folder)? {
        return Ok(key);
    }
    let mut key = [0_u8; REPORT_KEY_LENGTH];
    getrandom::fill(&mut key).map_err(io::Error::other)?;
    make_key(data_folder, key)
}

fn read_key(data_folder: &RemovalRoot) -> io::Result<Option<[u8; REPORT_KEY_LENGTH]>> {
    let path = data_folder.path().join(REPORT_KEY_FILE_NAME);
    let snapshot = FileSnapshot::read_isolated(data_folder.held()?, &path, REPORT_KEY_LENGTH)?;
    data_folder.verify()?;
    snapshot
        .map(|snapshot| {
            snapshot.bytes.try_into().map_err(|_damaged_key| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the crash report key is damaged",
                )
            })
        })
        .transpose()
}

// Makes `key` the install's key, whole or not at all, unless another pass made one first, and
// answers the key that stands.
fn make_key(
    data_folder: &RemovalRoot,
    key: [u8; REPORT_KEY_LENGTH],
) -> io::Result<[u8; REPORT_KEY_LENGTH]> {
    match write_file_atomically_while(
        &data_folder.path().join(REPORT_KEY_FILE_NAME),
        &key,
        data_folder.held()?,
        ConditionalWrite::CreatePrivateRecord,
        || data_folder.verify().map(|()| true),
        |_| true,
    )
    .map_err(io::Error::other)?
    {
        Some(_) => Ok(key),
        None => read_key(data_folder)?.ok_or_else(|| io::ErrorKind::NotFound.into()),
    }
}

// The report of the dump at `dump`, with the panic record beside it.
async fn build_report(
    bytes: &[u8],
    panic_record: io::Result<Option<Vec<u8>>>,
    key: &[u8; REPORT_KEY_LENGTH],
    deps: &CrashReportDeps,
) -> Result<CrashReport, DumpBuildError> {
    let minidump = Minidump::read(bytes).map_err(DumpBuildError::Read)?;
    // Keep the processor's unwind state out of the pass and its cancellation
    // waits. Only a readable dump needs this allocation.
    let state = Box::pin(minidump_processor::process_minidump(
        &minidump,
        &MultiSymbolProvider::new(),
    ))
    .await
    .map_err(DumpBuildError::Process)?;
    let stack = crashing_stack(&state).ok_or(DumpBuildError::NoCrashingThread)?;
    let annotations = minidump
        .get_stream::<MinidumpCrashpadInfo>()
        .ok()
        .map(|info| info.simple_annotations);
    let annotation = |name: &str| {
        annotations
            .as_ref()
            .and_then(|annotations| annotations.get(name).cloned())
    };
    let process_type =
        annotation(PROCESS_TYPE_ANNOTATION).unwrap_or_else(|| SERVICE_PROCESS_TYPE.to_owned());
    let app_version =
        annotation(APP_VERSION_ANNOTATION).unwrap_or_else(|| deps.app_version.clone());
    let panic = match panic_record.map_err(DumpBuildError::PanicRead)?.as_deref() {
        Some(bytes) => {
            let record: PanicRecord = serde_json::from_slice(bytes)
                .map_err(StoredJsonFault::from)
                .map_err(DumpBuildError::Panic)?;
            Some(CrashPanic {
                message: status_text(&strip(&record.message, key)),
                location: status_text(&strip(&cut_to_file_name(&record.location), key)),
            })
        }
        None => None,
    };
    let crashed_at = jiff::Timestamp::try_from(state.time)
        .ok()
        .and_then(WireInstant::from_timestamp)
        .unwrap_or_else(WireInstant::now);
    Ok(CrashReport {
        crashed_at,
        process_type: status_text(&process_type),
        app_version: status_text(&app_version),
        service_version: status_text(&deps.service_version),
        platform: status_text(&platform_name(state.system_info.os)),
        stack,
        panic,
    })
}

// The crashing thread's frames that sit in a module, at most the report's bound.
fn crashing_stack(
    state: &ProcessState,
) -> Option<BoundedVec<CrashStackFrame, 0, CRASH_REPORT_STACK_MAX_FRAMES>> {
    let thread = state.threads.get(state.requesting_thread?)?;
    let frames: Vec<CrashStackFrame> = thread
        .frames
        .iter()
        .filter_map(|frame| {
            let module = frame.module.as_ref()?;
            let code_file = module.code_file();
            let name = cut_to_file_name(&code_file);
            Some(CrashStackFrame {
                module: CrashModuleFileName::new(name)?,
                offset: SafeInt::new(frame.instruction.saturating_sub(module.base_address()))?,
            })
        })
        .take(CRASH_REPORT_STACK_MAX_FRAMES)
        .collect();
    BoundedVec::new(frames)
}

// `text` with every credential and URL query scrubbed, every path cut to its file name and every
// UUID replaced by its keyed hash.
fn strip(text: &str, key: &[u8; REPORT_KEY_LENGTH]) -> String {
    let scrubbed = strip_url_queries(&scrub_credentials(text));
    let cut = UNIX_PATH.replace_all(&scrubbed, |captures: &Captures<'_>| {
        let boundary = &captures[1];
        let path = &captures[0][boundary.len()..];
        format!("{boundary}{}", cut_to_file_name(path))
    });
    let cut = UNC_PATH.replace_all(&cut, |captures: &Captures<'_>| {
        cut_to_file_name(&captures[0])
    });
    let cut = DRIVE_PATH.replace_all(&cut, |captures: &Captures<'_>| {
        cut_to_file_name(&captures[0])
    });
    UUID.replace_all(&cut, |captures: &Captures<'_>| {
        let hash = blake3::keyed_hash(key, captures[0].to_ascii_lowercase().as_bytes()).to_hex();
        format!("id-{}", &hash[..HASHED_ID_LENGTH])
    })
    .into_owned()
}

// The last component of a path written with either separator, its trailing separator dropped.
fn cut_to_file_name(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

// A report's text, cut to its bound; empty text reads as a dash, since none may be empty.
fn status_text(text: &str) -> BoundedText<1, DAEMON_STATUS_TEXT_MAX_LEN> {
    let kept = cut_to_code_points(text, DAEMON_STATUS_TEXT_MAX_LEN);
    BoundedText::new(if kept.is_empty() {
        "-".to_owned()
    } else {
        kept.to_owned()
    })
    .expect("cut, non-empty text is within the bound")
}

// The platform a dump's system names, in Node's spelling where it is one of the three.
fn platform_name(os: Os) -> String {
    match os {
        Os::MacOs => "darwin".to_owned(),
        Os::Linux => "linux".to_owned(),
        Os::Windows => "win32".to_owned(),
        Os::Ios | Os::Solaris | Os::Android | Os::Ps3 | Os::NaCl | Os::Unknown(_) => {
            os.long_name().into_owned()
        }
    }
}

#[cfg(test)]
mod tests;

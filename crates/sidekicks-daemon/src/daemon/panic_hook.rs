//! The service's end on a panic: a panic in any thread or task is written, its credentials
//! scrubbed, to the service log and to one record in the crash reports folder, its message and
//! place are sent to the crash monitor once the service is connected to one, the log's file is
//! flushed, and the process aborts, so the supervisor restarts the service rather than leaving it
//! running without the work that panicked; the abort is the crash the monitor writes a dump of.

use std::backtrace::Backtrace;
use std::io::Write as _;
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use flexi_logger::writers::ArcFileLogWriter;
use jiff::Timestamp;
use sidekicks_ipc::redaction::{scrub_credentials, strip_url_queries};
use sidekicks_platforms::{ConditionalWrite, write_file_atomically_while};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::standard_error::write_error_line;
use sidekicks_store::data_folder::removal::RemovalRoot;

use crate::daemon::crash::monitor::{PanicRecord, mark_crashing, send_panic_record};
use crate::daemon::service_log::CRASH_REPORTS_FOLDER_NAME;

const PANIC_TIME: &str = "%Y-%m-%dT%H-%M-%S-%3fZ";

// Counts this run's crash records, so two panics in one millisecond never write one name.
static CRASH_RECORD_COUNT: AtomicU64 = AtomicU64::new(0);

// The crash monitor each panic's record is sent to, once the service has connected to one.
static CRASH_MONITOR: Mutex<Option<Arc<minidumper::Client>>> = Mutex::new(None);

/// Keep the active handler and its panic destination together. Dropping it
/// clears only this registration, before the next handler can attach.
#[must_use]
pub(crate) struct PanicMonitor {
    _handler: crash_handler::CrashHandler,
    client: Arc<minidumper::Client>,
}

/// Installs the hook every panic runs before it unwinds: it logs the panic, its place, its thread
/// and its backtrace, writes them to a new record in `data_folder`'s crash reports folder, flushes
/// `log_file` and aborts the process, the one place the service ends itself.
pub(crate) fn install_panic_hook(data_folder: &RemovalRoot, log_file: Option<ArcFileLogWriter>) {
    let data_folder = data_folder.downgrade();
    std::panic::set_hook(Box::new(move |panic| {
        mark_crashing();
        let (message, place) = panic_message_and_place(panic);
        let report = strip_url_queries(&scrub_credentials(&describe_panic(&message, &place)));
        tracing::error!(report = %report, "the background service panicked and stops");
        // Cloned out, so the send's bounded wait holds no lock.
        let monitor = lock(&CRASH_MONITOR).clone();
        if let Some(monitor) = monitor
            && let Err(error) = send_panic_record(
                &monitor,
                &PanicRecord {
                    message: strip_url_queries(&scrub_credentials(&message)),
                    location: place,
                },
            )
        {
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "the panic's record could not be sent to the crash monitor"
            );
        }
        if let Some(data_folder) = data_folder()
            && let Err(error) = write_crash_record(&data_folder, &report)
        {
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "the panic's crash record could not be written"
            );
        }
        if let Some(mut log_file) = log_file.clone()
            && let Err(error) = log_file.flush()
        {
            // The log's file is what failed, so standard error alone is left to say so.
            write_error_line(&format!(
                "the service log could not be flushed before the panic's end: {error}"
            ));
        }
        std::process::abort();
    }));
}

/// Sends each later panic's message and place to the crash monitor `client` reaches, before the
/// abort that asks it for a dump, in place of the monitor an earlier call named.
pub(crate) fn send_panics_to_monitor(
    handler: crash_handler::CrashHandler,
    client: Arc<minidumper::Client>,
) -> PanicMonitor {
    *lock(&CRASH_MONITOR) = Some(Arc::clone(&client));
    PanicMonitor {
        _handler: handler,
        client,
    }
}

impl Drop for PanicMonitor {
    fn drop(&mut self) {
        let mut current = lock(&CRASH_MONITOR);
        if current
            .as_ref()
            .is_some_and(|client| Arc::ptr_eq(client, &self.client))
        {
            *current = None;
        }
    }
}

/// The crash monitor's client each later panic's record is sent to, once one is named.
#[cfg(test)]
pub(crate) fn panic_monitor() -> Option<Arc<minidumper::Client>> {
    lock(&CRASH_MONITOR).clone()
}

// The panic's message and the place in the source it was raised at.
fn panic_message_and_place(panic: &PanicHookInfo<'_>) -> (String, String) {
    let message = panic
        .payload()
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| panic.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with no message".to_owned());
    let place = panic.location().map_or_else(
        || "an unknown place".to_owned(),
        |location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        },
    );
    (message, place)
}

// The panic's message, place, thread and backtrace, one report.
fn describe_panic(message: &str, place: &str) -> String {
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("an unnamed thread");
    format!(
        "{message}\nat {place}, in {thread_name}\n{}",
        Backtrace::force_capture()
    )
}

/// Recognize only names generated by this panic hook.
pub(crate) fn is_panic_record(name: &str) -> bool {
    let Some((time, count)) = name
        .strip_prefix("panic-")
        .and_then(|name| name.strip_suffix(".txt"))
        .and_then(|name| name.rsplit_once('-'))
    else {
        return false;
    };
    count
        .parse::<u64>()
        .is_ok_and(|value| value.to_string() == count)
        && jiff::civil::DateTime::strptime(PANIC_TIME, time)
            .is_ok_and(|stamp| stamp.strftime(PANIC_TIME).to_string() == time)
}

// Publish only into the app's own reports folder and only under a fresh name.
fn write_crash_record(data: &RemovalRoot, report: &str) -> std::io::Result<()> {
    let folder = data.ensure_diagnostic_folder(&data.path().join(CRASH_REPORTS_FOLDER_NAME))?;
    let record = folder.path().join(format!(
        "panic-{}-{}.txt",
        Timestamp::now().strftime(PANIC_TIME),
        CRASH_RECORD_COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut verified = Ok(());
    let published = write_file_atomically_while(
        &record,
        report.as_bytes(),
        folder.held()?,
        ConditionalWrite::Private(None),
        || folder.verify().map(|()| true),
        |_| {
            verified = folder.verify();
            verified.is_ok()
        },
    )
    .map_err(std::io::Error::other)?;
    verified?;
    published
        .map(drop)
        .ok_or_else(|| std::io::ErrorKind::AlreadyExists.into())
}

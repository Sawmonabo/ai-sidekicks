//! Socket updates and run admission share one pending switch and one hand-over per agent.

use std::path::Path;
use std::sync::Arc;

use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_workspace::git::process::GitRunner;

use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::session_services::SessionServices;
use crate::hand_over::TranscriptFileWriter;
use crate::ipc::handlers::agent::subscribe::AgentRowChanges;
use crate::orchestration::provider_switch::ProviderSwitches;

/// Attaches the daemon's switch service to the queue before recovery can start a run.
/// A second registration fails startup.
pub(super) fn register_switches(
    database: &DatabaseFile,
    session: &SessionServices,
    account_reader: Arc<dyn ProviderAccountReader>,
    providers: Arc<ProviderRegistry>,
    settings_file: Arc<MachineSettingsFile>,
    data_folder: &Path,
    git: GitRunner,
) -> Result<Arc<ProviderSwitches>, PortRegistrationError> {
    let switches = Arc::new(ProviderSwitches {
        voice: Arc::clone(&session.changes.voice),
        read_damaged_from_sequence: Arc::clone(&database.read_damaged_from_sequence),
        pool: Arc::clone(&database.pool),
        writer: Arc::clone(&database.writer),
        appender: Arc::clone(&session.appender),
        account_reader,
        providers,
        locks: KeyedLock::new(),
        interrupts: KeyedLock::new(),
        settings_file,
        sessions: Arc::clone(&session.provider_sessions),
        transcripts: TranscriptFileWriter::new(
            Arc::clone(&database.pool),
            Arc::clone(&database.read_damaged_from_sequence),
            data_folder.to_path_buf(),
        ),
        git,
        agent_changes: AgentRowChanges::default(),
    });
    session
        .queue
        .admission()
        .register_switches(Arc::clone(&switches) as Arc<_>)?;
    Ok(switches)
}

//! `daemon.status.read`: the service's own facts in one reply, for Settings › Runtime and
//! `sidekicks daemon status`. Processor and memory are read on each call, never on a timer; a call
//! whose reading fails still answers, with both `null` and the failure in the service log, and so
//! does one whose wake helper status cannot be read, with no `wakeHelper`.

use std::collections::BTreeMap;
use std::sync::Arc;

use futures::FutureExt as _;
use jiff::Timestamp;
use sidekicks_contracts::daemon::status::{
    DAEMON_STATUS_TEXT_MAX_LEN, DaemonMemoryReading, DaemonProcessState, DaemonProcessorReading,
    DaemonStatusRead, DaemonStatusReadResponse, DaemonWorkspaceStatus, DaemonWslDistribution,
    DaemonWslDistributionStatus,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::message::JSON_RPC_ID_MAX_BYTES;
use sidekicks_contracts::jsonrpc::negotiation::CURRENT_PROTOCOL_VERSION;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::place::{Place, PlacedPath};
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::provider::account::methods::ProviderWakeHelperState;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_contracts::wire::number::Percent;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_platforms::service::service_image;
use sidekicks_platforms::{EntryIdentity, Spawner, wsl};
use sidekicks_provider::account::wake_helper::{MachineWakeHelper, wake_helper_state};
use sidekicks_recovery::status::RecoveryStatusTracker;
use sidekicks_store::credential_store::items::SecretItems;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    place_column, text_column, unsigned_integer_column,
};
use sidekicks_store::machine::identity_key::MachineIdentity;
use sidekicks_workspace::git::worktree::occupancy::standing_folders_sql;
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::OnceCell;

use crate::agent_tools::executor::OfferedSessionTools;
use crate::daemon::process_tree_usage::ProcessTreeUsageReader;

/// The running daemon's facts the status read reports.
pub(crate) struct StatusMethodsDeps {
    /// The same offer used by the provider ports, fixed before opening the socket.
    pub(crate) session_tools: OfferedSessionTools,
    /// The live distribution connections, observed without starting any of them.
    pub(crate) spawner: Spawner,
    /// The daemon's own process as the system knows it, read once at its start.
    pub(crate) process_identity: ProcessIdentity,
    /// Where the daemon is in its own life at the moment of the call.
    pub(crate) read_process_state: Arc<dyn Fn() -> DaemonProcessState + Send + Sync>,
    /// Where the daemon stands in its recovery from the last restart.
    pub(crate) recovery: Arc<RecoveryStatusTracker>,
    /// The reads the recovery state checks its halted runs through.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The service's own release version.
    pub(crate) version: ReleaseVersion,
    /// The socket the daemon listens on.
    pub(crate) transport_endpoint: BoundedText<1, DAEMON_STATUS_TEXT_MAX_LEN>,
    /// The data folder this daemon holds.
    pub(crate) data_directory: FilesystemPath,
    /// When the daemon started.
    pub(crate) started_at: Timestamp,
    /// Reads the daemon's process and every process under it.
    pub(crate) usage_reader: Arc<ProcessTreeUsageReader>,
    /// The daemon's secrets, read for the items file while it holds them.
    pub(crate) secret_items: Arc<SecretItems>,
    /// This machine's two keys, whose last read the status reports while they are not held.
    pub(crate) machine_identity: Arc<MachineIdentity>,
    /// The current sign-in and the transport secured by that issuer.
    pub(crate) hosted_account: Arc<crate::hosted_account::HostedSignIn>,
    /// The wake preference decides whether the wake helper is reported.
    pub(crate) settings: tokio::sync::watch::Receiver<MachineSettings>,
    /// The machine's wake helper; `None` on a system with none.
    pub(crate) wake_helper: Option<Arc<dyn MachineWakeHelper>>,
}

/// Registers `daemon.status.read`, a read-only query. Fails the start when the method is already
/// registered.
pub(crate) fn register_status_methods(
    registry: &mut MethodRegistryBuilder,
    deps: StatusMethodsDeps,
) -> Result<(), RegistrationError> {
    let deps = Arc::new(deps);
    registry.register::<DaemonStatusRead, _>(move |_: EmptyPayload, _context: HandlerContext| {
        let deps = Arc::clone(&deps);
        async move { read_status(&deps).await }.boxed()
    })
}

// The status at this call; a failed processor and memory reading reads as `null` for both.
async fn read_status(deps: &StatusMethodsDeps) -> Result<DaemonStatusReadResponse, HandlerError> {
    let usage = match deps
        .usage_reader
        .read_combined(std::process::id(), &deps.spawner)
        .await
    {
        Ok(usage) => Some(usage),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "The processor and memory reading failed"
            );
            None
        }
    };
    let read_at_timestamp = Timestamp::now();
    let read_at = WireInstant::from_timestamp(read_at_timestamp)
        .ok_or_else(|| internal("the clock reads before the year 0000"))?;
    let started_at = WireInstant::from_timestamp(deps.started_at)
        .ok_or_else(|| internal("the start reads before the year 0000"))?;
    let uptime_ms = u64::try_from(
        read_at_timestamp
            .duration_since(deps.started_at)
            .as_millis()
            .max(0),
    )
    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    let (processor, memory) = match usage {
        Some(usage) => (
            Some(DaemonProcessorReading {
                percent: Percent::new(usage.processor_percent.clamp(0.0, 100.0))
                    .ok_or_else(|| internal("the processor share is not a number"))?,
                read_at: read_at.clone(),
            }),
            Some(DaemonMemoryReading {
                resident_bytes: SafeInt::new(usage.resident_bytes)
                    .ok_or_else(|| internal("the resident bytes pass the safe integers"))?,
                read_at,
            }),
        ),
        None => (None, None),
    };
    let recovery = deps.recovery.read(&deps.reads).await;
    let secrets_file = deps
        .secret_items
        .secrets_file()
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    let (hosted_account, relay) = deps.hosted_account.status();
    let mut response = DaemonStatusReadResponse {
        process_state: (deps.read_process_state)(),
        process_identity: deps.process_identity.clone(),
        process_image: read_process_image().await,
        version: deps.version.clone(),
        protocol_version: BoundedText::new(CURRENT_PROTOCOL_VERSION.to_owned())
            .ok_or_else(|| internal("the protocol version is no status text"))?,
        transport_endpoint: deps.transport_endpoint.clone(),
        started_at,
        uptime_ms: SafeInt::new(uptime_ms)
            .ok_or_else(|| internal("the uptime passes the safe integers"))?,
        data_directory: deps.data_directory.clone(),
        workspaces: None,
        processor,
        memory,
        recovery,
        relay,
        wsl: read_distributions(deps).await?,
        secrets_file,
        machine_key: deps.machine_identity.machine_key().await,
        app_tools_failure: deps
            .session_tools
            .get()
            .expect("the tool offer is registered before the socket opens")
            .failure
            .as_ref()
            .map(|cause| {
                BoundedText::new(cause.clone())
                    .expect("the app tools startup messages fit the status line")
            }),
        wake_helper: read_wake_helper(deps).await,
        hosted_account,
    };
    response.workspaces = match read_workspaces(&deps.reads, &response).await {
        Ok(workspaces) => Some(workspaces),
        Err(error) => {
            tracing::warn!(
                error = error.as_ref() as &(dyn std::error::Error + 'static),
                "The workspace folders could not be read"
            );
            None
        }
    };
    Ok(response)
}

// Replacing the installation cannot change this process's mapped executable.
// Keep status available on a failed read, but withhold the proof an update needs.
async fn read_process_image() -> Option<BoundedText<1, DAEMON_STATUS_TEXT_MAX_LEN>> {
    static IMAGE: OnceCell<Option<EntryIdentity>> = OnceCell::const_new();
    let image = IMAGE
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(service_image)
                .await
                .map_err(std::io::Error::other)?
        })
        .await;
    match image {
        Ok(Some(identity)) => BoundedText::new(identity.to_string()),
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "The service executable could not be identified"
            );
            None
        }
    }
}

// Keep the service's diagnostic reply available even with a large recovery block or library.
// Count the tail in this same SQLite snapshot without holding those paths in memory.
async fn read_workspaces(
    reads: &DatabaseReadPool,
    response: &DaemonStatusReadResponse,
) -> Result<DaemonWorkspaceStatus, Box<dyn std::error::Error + Send + Sync>> {
    // Allow for the RPC envelope, the largest echoed id, and the object around the
    // folder array including a full-width omitted count. The other readings are final.
    const OVERHEAD: usize = JSON_RPC_ID_MAX_BYTES + 128;
    let available = MAX_MESSAGE_BYTES
        .saturating_sub(json_utf8_byte_length(response)? + OVERHEAD)
        .min(PAGE_MAX_BYTES);
    let mut remaining = available
        .checked_sub(2)
        .ok_or("no room for workspace status")?;
    reads
        .read(ReadLength::Short, move |reader| {
            let mut statement = reader.prepare(&standing_folders_sql())?;
            let mut rows = statement.query([])?;
            let mut folders = Vec::new();
            let mut omitted = 0_u64;
            while let Some(row) = rows.next()? {
                if omitted > 0 {
                    omitted += 1;
                    continue;
                }
                let folder = PlacedPath {
                    path: text_column(row, 1, FilesystemPath::new)?,
                    place: distribution_place(place_column(row, 0)?.as_ref()).cloned(),
                };
                let size = json_utf8_byte_length(&folder)? + usize::from(!folders.is_empty());
                if let Some(left) = remaining.checked_sub(size) {
                    remaining = left;
                    folders.push(folder);
                } else {
                    omitted = 1;
                }
            }
            Ok(DaemonWorkspaceStatus {
                folders: UniqueList::new(folders).expect("any number of distinct folders"),
                omitted_count: SafeInt::new(omitted).ok_or("too many workspace folders")?,
            })
        })
        .await
}

// Count kept sessions even when this process has never opened their distribution.
async fn read_distributions(
    deps: &StatusMethodsDeps,
) -> Result<Option<UniqueList<DaemonWslDistribution, 1, { usize::MAX }>>, HandlerError> {
    if !wsl::is_host(&deps.spawner) {
        return Ok(None);
    }
    let since = wsl::unavailable_since(&deps.spawner);
    let mut statuses = wsl::statuses(&deps.spawner)
        .into_iter()
        .filter_map(|(place, status)| {
            let rollback = wsl::rollback(&deps.spawner, &place);
            (rollback.is_some() || matches!(status, DaemonWslDistributionStatus::Running {}))
                .then_some((place.distro, (status, 0_u64, rollback)))
        })
        .collect::<BTreeMap<_, _>>();
    let readings = deps
        .reads
        .read(ReadLength::Short, move |reader| {
            let mut query = reader.prepare(
                "SELECT place, count(*) FROM sessions WHERE place IS NOT NULL GROUP BY place",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(Place::Wsl(place)) = place_column(row, 0)? {
                    let (_, count, _) = statuses.entry(place.distro).or_insert_with(|| {
                        let status = since
                            .clone()
                            .map_or(DaemonWslDistributionStatus::Stopped {}, |since| {
                                DaemonWslDistributionStatus::NotAnswering { since }
                            });
                        (status, 0, None)
                    });
                    *count += unsigned_integer_column(row, 1)?;
                }
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(statuses)
        })
        .await
        .map_err(HandlerError::Internal)?;
    if readings.is_empty() {
        return Ok(None);
    }
    let lines = readings
        .into_iter()
        .map(|(distro, (status, count, rollback))| {
            Ok(DaemonWslDistribution {
                distro,
                status,
                rollback,
                session_count: SafeInt::new(count)
                    .ok_or_else(|| internal("too many sessions in one distribution"))?,
            })
        })
        .collect::<Result<Vec<_>, HandlerError>>()?;
    Ok(Some(
        UniqueList::new(lines).expect("one line per distribution"),
    ))
}

// Omit a changing installation instead of delaying status behind an administrator prompt.
async fn read_wake_helper(deps: &StatusMethodsDeps) -> Option<ProviderWakeHelperState> {
    let helper = deps.wake_helper.as_ref()?;
    let _settings = helper.settings().try_read().ok()?;
    if !deps.settings.borrow().wake_for_window_start {
        return None;
    }
    match helper.status().await {
        Ok(status) => deps
            .settings
            .borrow()
            .wake_for_window_start
            .then(|| wake_helper_state(status)),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the wake helper's status could not be read"
            );
            None
        }
    }
}

// A fault inside the daemon, answered `-32603` with no detail.
fn internal(why: &'static str) -> HandlerError {
    HandlerError::Internal(why.into())
}

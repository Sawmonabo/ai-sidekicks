//! Start the local machine's watches, scheduler and search index on the open database.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_platforms::{KeepAwakeHold, PowerSourceWatch, WakeWatch, WallClock, WallClockTimer};
use sidekicks_session::search::index::live::{LiveIndex, LiveIndexOptions};
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::machine::local::{LocalMachine, read_or_mint_local_machine};
use tokio::sync::watch;

use super::error::DaemonStartError;
use crate::daemon::keep_awake::{KeepAwakeDeps, keep_machine_awake};
use crate::daemon::machine_settings::file::MachineSettingsFile;
use crate::daemon::process::DaemonProcess;
use crate::daemon::process::jobs::IdleMemoryCollect;
use crate::daemon::process::method_inputs::wire_forms::device_id_of;

pub(super) struct MachineServices {
    pub(super) machine: LocalMachine,
    pub(super) machine_device_id: DeviceId,
    pub(super) live_settings: watch::Receiver<MachineSettings>,
    pub(super) idle_memory: Arc<IdleMemoryCollect>,
    pub(super) wall_clock: Arc<dyn WallClock>,
    pub(super) scheduler: Arc<Scheduler>,
    pub(super) search_index: Arc<LiveIndex>,
}

impl DaemonProcess {
    pub(super) async fn start_machine_services(
        &mut self,
        settings: &MachineSettingsFile,
        daemon_program: &Path,
        index_folder: PathBuf,
    ) -> Result<MachineServices, DaemonStartError> {
        let database = self
            .database
            .as_ref()
            .expect("the database opens before machine services");
        let live_runs = database.live_runs.clone();
        let idle_memory = Arc::clone(self.idle_memory.insert(Arc::new(IdleMemoryCollect::start(
            live_runs.clone(),
            self.work_stop.clone(),
        ))));
        // The power source is heard for as long as the hold moves.
        let power_source = PowerSourceWatch::start();
        let live_settings = settings
            .watch()
            .await
            .map_err(DaemonStartError::MachineSettings)?;
        let keep_awake = KeepAwakeDeps {
            hold: KeepAwakeHold::new().map_err(DaemonStartError::KeepAwake)?,
            live_runs: live_runs.clone(),
            settings: live_settings.clone(),
            is_on_power: power_source.receiver(),
            stop: self.work_stop.clone(),
        };
        self.keep_awake = Some(tokio::spawn(async move {
            keep_machine_awake(keep_awake).await;
            drop(power_source);
        }));
        let machine =
            read_or_mint_local_machine(&database.pool, &database.writer, &self.spawner).await?;
        let machine_device_id = device_id_of(&machine.machine_id)?;
        let wall_clock: Arc<dyn WallClock> =
            Arc::new(WallClockTimer::new().map_err(DaemonStartError::WallClock)?);
        // With no wake heard, a wall-clock job still runs at its instant, only not at once after
        // a sleep that passed it.
        let wake_watch = match WakeWatch::start().await {
            Ok(wake_watch) => Some(wake_watch),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the computer's wakes cannot be heard, so the scheduler runs without them"
                );
                None
            }
        };
        let scheduler = Arc::clone(self.scheduler.insert(Arc::new(Scheduler::start(
            Arc::clone(&wall_clock),
            wake_watch,
            live_runs,
        ))));
        let search_index = Arc::clone(self.search_index.insert(Arc::new(LiveIndex::start(
            LiveIndexOptions {
                find_descriptor: crate::provider_table::table_descriptor_lookup(),
                database_path: database.database_path.clone(),
                index_folder,
                program: daemon_program.to_path_buf(),
                spawner: self.spawner.clone(),
                reads: Arc::clone(&database.pool),
                writer: Arc::clone(&database.writer),
                scheduler: Arc::clone(&scheduler),
            },
        ))));
        Ok(MachineServices {
            machine,
            machine_device_id,
            live_settings,
            idle_memory,
            wall_clock,
            scheduler,
            search_index,
        })
    }
}

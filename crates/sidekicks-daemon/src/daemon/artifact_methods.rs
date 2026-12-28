//! Builds the artifact store over the daemon's one database and registers the `artifact.*` calls it
//! answers: the three ingest calls, publish, list, read and export. The store sits in the data
//! folder, the content-addressed payloads in `objects/` and the spools of ingests and publishes
//! beside them in `spool/`, on one volume, so a spool moves into the store by a rename. Its start
//! schedules the ingest reaper on the daemon's one scheduler: a pass at once, which clears the
//! spools a stopped daemon left, then one every ten minutes; each pass also sweeps the payloads no
//! reference names, which a crash between a delete and its reclaim leaves behind.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_artifact::admission::UploadAdmission;
use sidekicks_artifact::attachment_resolver::ArtifactAttachmentResolver;
use sidekicks_artifact::ingest::service::ArtifactIngestService;
use sidekicks_artifact::ingest_worker::IngestWorker;
use sidekicks_artifact::payload_store::PayloadStore;
use sidekicks_artifact::publish::ArtifactPublishService;
use sidekicks_artifact::staging::StagedAttachmentStore;
use sidekicks_artifact::validation::ArtifactPipeline;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_platforms::{Spawner, WallClock, volume_free_bytes};
use sidekicks_queue::memory_gate::MemoryGate;
use sidekicks_std::scheduler::budget::{
    BudgetTerm, JobBudget, JobWorkload, MeteredJobOutcome, metered_job,
};
use sidekicks_std::scheduler::{
    JobCadence, JobCondition, ScheduleError, ScheduledJobHandle, ScheduledJobOutcome, Scheduler,
};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use crate::daemon::process::method_inputs::budget::memory_gate;
use crate::ipc::handlers::artifact::ingest::register_artifact_ingest;
use crate::ipc::handlers::artifact::list::register_artifact_list;
use crate::ipc::handlers::artifact::publish::register_artifact_publish;
use crate::ipc::handlers::artifact::read::register_artifact_access;

/// The artifact store's folder in the data folder.
pub(crate) const ARTIFACTS_FOLDER_NAME: &str = "artifacts";

// How often the reaper looks for streams past their lifetime and spools gone unwritten: often
// enough that a stream is ended within minutes of its six-hour lifetime.
const INGEST_REAPER_INTERVAL: Duration = Duration::from_mins(10);

// What a reaper pass counts its work in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IngestReaperWorkUnit {
    // Artifacts the ingest reaper or the orphan sweep examined.
    ArtifactsExamined,
    // Passes, one each, for the fixed work every pass does.
    Runs,
}

// A reaper pass's processor budget, the reap's and the orphan sweep's work together: 20 µs per
// artifact examined, and 5 ms for the work every pass does whatever it finds, its two listings
// and its statements.
const INGEST_REAPER_BUDGET: JobBudget<IngestReaperWorkUnit> = JobBudget::new(&[
    BudgetTerm {
        figure: Duration::from_micros(20),
        per: 1,
        unit: IngestReaperWorkUnit::ArtifactsExamined,
    },
    BudgetTerm {
        figure: Duration::from_millis(5),
        per: 1,
        unit: IngestReaperWorkUnit::Runs,
    },
]);

/// What the artifact store is built from.
pub(crate) struct ArtifactMethodsDeps {
    /// The local device whose save dialog can select a destination.
    pub(crate) machine_device_id: DeviceId,
    /// The daemon's one event log, which each artifact's rows are written with.
    pub(crate) event_log: Arc<EventLogService>,
    /// The daemon's database readers.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The daemon's one writer, which each session's staged set is written through.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The daemon's data folder; the store lives in its `artifacts` folder.
    pub(crate) data_folder: RemovalRoot,
    /// The daemon's child process spawner.
    pub(crate) spawner: Spawner,
    /// The executable to start in ingest mode.
    pub(crate) daemon_program: PathBuf,
    /// Stops preview work at shutdown.
    pub(crate) stop: CancellationToken,
    /// The clock a stream's lifetime is read on.
    pub(crate) clock: Arc<dyn WallClock>,
}

/// Why the artifact store could not be built.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ArtifactMethodsError {
    /// The store's payload folder could not be opened.
    #[error("the artifact store's payload folder could not be opened")]
    PayloadStore(#[source] std::io::Error),
    /// The blocking task that opened the payload folder ended before it finished.
    #[error("the artifact store's payload folder opening ended before it finished")]
    Interrupted(#[source] JoinError),
    /// A call was already registered.
    #[error(transparent)]
    Registration(#[from] RegistrationError),
}

/// The artifact store's background work, and its binding of a message's files to stored copies.
pub(crate) struct ArtifactMethods {
    /// Free space shared by uploads and resumable session transfers.
    pub(crate) admission: Arc<UploadAdmission>,
    /// Binds the files a message carries to their stored copies, for the drivers to hand over.
    pub(crate) attachments: Arc<ArtifactAttachmentResolver>,
    /// Stores the daemon's own payloads, for the plan record and a chat's versions.
    pub(crate) publisher: Arc<ArtifactPublishService>,
    /// The stored payloads, which the data export copies each session's files from.
    pub(crate) payloads: Arc<PayloadStore>,
    /// Shares admission and preview generation with a chat's version recorder.
    pub(crate) pipeline: Arc<ArtifactPipeline>,
    /// The one gate for the run queue, workflow steps and ingest.
    pub(crate) memory_gate: Arc<MemoryGate>,
    /// Each session's staged files, copied in through the same ingest `artifact.ingest.*` runs.
    pub(crate) staged_attachments: Arc<StagedAttachmentStore>,
    /// The daemon closes unfinished streams before releasing its data folder.
    pub(crate) ingest: Arc<ArtifactIngestService>,
    reads: Arc<DatabaseReadPool>,
}

impl ArtifactMethods {
    /// Schedules the ingest reaper on `scheduler`, a pass at once then one every ten minutes;
    /// called once, after the daemon's recovery pass has ended. Canceling the handle ends future
    /// passes. Fails when the scheduler has stopped.
    pub(crate) fn start(&self, scheduler: &Scheduler) -> Result<ScheduledJobHandle, ScheduleError> {
        scheduler.schedule_job(
            "ingest reaper",
            JobCondition::Always,
            JobCadence::Repeating {
                first_delay: Duration::ZERO,
                interval: INGEST_REAPER_INTERVAL,
            },
            self.reaper_pass(),
        )
    }

    // One reaper pass, metered against its processor budget: the ingest's reap, then the orphan
    // sweep, which runs whether the reap failed or not.
    fn reaper_pass(
        &self,
    ) -> impl FnMut(CancellationToken) -> BoxFuture<'static, ScheduledJobOutcome> + Send + 'static
    {
        let ingest = Arc::clone(&self.ingest);
        let payloads = Arc::clone(&self.payloads);
        let reads = Arc::clone(&self.reads);
        metered_job(
            INGEST_REAPER_BUDGET,
            Box::new(move |_stop| {
                let ingest = Arc::clone(&ingest);
                let payloads = Arc::clone(&payloads);
                let reads = Arc::clone(&reads);
                async move { run_reaper_pass(&ingest, &payloads, &reads).await }.boxed()
            }),
        )
    }
}

/// Builds the artifact store and registers its calls on `registry`, the payload folder opened on
/// the blocking pool before any call is registered. Fails when the payload folder cannot be opened
/// or a call is already registered.
pub(crate) async fn register_artifact_methods(
    registry: &mut MethodRegistryBuilder,
    deps: ArtifactMethodsDeps,
) -> Result<ArtifactMethods, ArtifactMethodsError> {
    let store_folder = deps.data_folder.path().join(ARTIFACTS_FOLDER_NAME);
    let spool_folder = store_folder.join("spool");
    let data_folder = deps.data_folder.path().to_owned();
    let (payloads, spool) = tokio::task::spawn_blocking(move || {
        let spool = deps.data_folder.ensure_private_folder(&spool_folder)?;
        let payloads = PayloadStore::new(deps.data_folder, &store_folder)?;
        Ok::<_, std::io::Error>((Arc::new(payloads), spool))
    })
    .await
    .map_err(ArtifactMethodsError::Interrupted)?
    .map_err(ArtifactMethodsError::PayloadStore)?;
    let memory_gate = memory_gate();
    let admission = Arc::new(
        UploadAdmission::new(spool, volume_free_bytes)
            .with_transfer_reservations(Arc::clone(&deps.reads)),
    );
    let pipeline = Arc::new(ArtifactPipeline::new(
        Arc::clone(&payloads),
        Arc::clone(&admission),
        IngestWorker::new(
            deps.spawner,
            deps.daemon_program,
            Arc::clone(&memory_gate),
            deps.stop,
        ),
    ));
    let appender = Arc::new(SessionEventAppender::new(
        deps.event_log,
        SESSION_EVENT_VERSION.clone(),
    ));
    let ingest = Arc::new(ArtifactIngestService::new(
        Arc::clone(&appender),
        Arc::clone(&deps.reads),
        Arc::clone(&pipeline),
        Arc::clone(&deps.clock),
    ));
    register_artifact_ingest(registry, Arc::clone(&ingest))?;
    let publisher = Arc::new(ArtifactPublishService::new(
        appender,
        Arc::clone(&deps.reads),
        Arc::clone(&pipeline),
        deps.clock,
    ));
    register_artifact_publish(registry, Arc::clone(&publisher))?;
    register_artifact_list(registry, Arc::clone(&deps.reads))?;
    register_artifact_access(
        registry,
        Arc::clone(&deps.reads),
        Arc::clone(&payloads),
        data_folder,
        deps.machine_device_id,
    )?;
    let staged_attachments = Arc::new(StagedAttachmentStore::new(
        Arc::clone(&deps.reads),
        deps.writer,
        Arc::clone(&ingest),
    ));
    Ok(ArtifactMethods {
        admission,
        publisher,
        attachments: Arc::new(ArtifactAttachmentResolver::new(
            Arc::clone(&deps.reads),
            Arc::clone(&payloads),
        )),
        ingest,
        payloads,
        pipeline,
        memory_gate,
        staged_attachments,
        reads: deps.reads,
    })
}

// One metered reaper pass: its workload is the pass itself and the artifacts the reap and the
// sweep examined. Fails with the reap's failure, the sweep's written to the service log beside it,
// or the sweep's alone.
async fn run_reaper_pass(
    ingest: &ArtifactIngestService,
    payloads: &PayloadStore,
    reads: &DatabaseReadPool,
) -> MeteredJobOutcome<IngestReaperWorkUnit> {
    let reaped = ingest.reap().await;
    let swept = payloads.sweep_orphans(reads).await;
    let examined = match (reaped, swept) {
        (Ok(reaped), Ok(swept)) => reaped.saturating_add(swept),
        (Ok(_), Err(sweep_failure)) => return Err(sweep_failure.into()),
        (Err(reap_failure), swept) => {
            if let Err(sweep_failure) = swept {
                tracing::warn!(
                    error = &sweep_failure as &(dyn std::error::Error + 'static),
                    "the orphan sweep failed beside the ingest reaper"
                );
            }
            return Err(reap_failure.into());
        }
    };
    let mut workload = JobWorkload::of(IngestReaperWorkUnit::Runs, 1);
    workload.add(IngestReaperWorkUnit::ArtifactsExamined, examined);
    Ok(Some(workload))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sha2::{Digest as _, Sha256};
    use sidekicks_artifact::payload_store::ContentHash;
    use sidekicks_artifact::test_store::{ArtifactTestStore, write_payload_reference};
    use sidekicks_contracts::trust_statement::DeviceId;
    use sidekicks_ipc::registry::MethodRegistryBuilder;
    use sidekicks_platforms::{Spawner, WallClockTimer};
    use sidekicks_session::run::engine::test_fixture::TEST_MACHINE_DEVICE;
    use tokio_util::sync::CancellationToken;

    use super::{ARTIFACTS_FOLDER_NAME, ArtifactMethodsDeps, register_artifact_methods};

    // One reaper pass sweeps the payloads no reference names and keeps a referenced one. Killed by
    // the sweep left out of the reaper's pass.
    #[tokio::test]
    async fn a_reaper_pass_sweeps_an_orphan_and_keeps_a_referenced_payload() {
        let store = ArtifactTestStore::open().await;
        let data_folder = tempfile::tempdir().expect("the data folder is made");
        let methods = register_artifact_methods(
            &mut MethodRegistryBuilder::new(),
            ArtifactMethodsDeps {
                machine_device_id: DeviceId::new(TEST_MACHINE_DEVICE.to_owned())
                    .expect("the test device id fits"),
                event_log: Arc::clone(&store.event_log),
                reads: Arc::clone(&store.reads),
                writer: Arc::clone(&store.writer),
                data_folder: super::RemovalRoot::open(data_folder.path())
                    .expect("the data folder opens"),
                spawner: Spawner::new(tokio::runtime::Handle::current())
                    .expect("the spawner starts"),
                daemon_program: std::env::current_exe().expect("the test's program is named"),
                stop: CancellationToken::new(),
                clock: Arc::new(WallClockTimer::new().expect("the test arms a wall clock")),
            },
        )
        .await
        .expect("the artifact store opens");
        let spool_folder = data_folder.path().join(ARTIFACTS_FOLDER_NAME).join("spool");
        std::fs::create_dir_all(&spool_folder).expect("the spool folder is made");
        let mut stored = Vec::new();
        for bytes in [b"referenced".as_slice(), b"orphaned".as_slice()] {
            let content_hash = ContentHash::of_sha256(&Sha256::digest(bytes));
            let spool = spool_folder.join(content_hash.as_str().replace(':', "-"));
            std::fs::write(&spool, bytes).expect("the spool is written");
            methods
                .payloads
                .admit_test_file(spool, &content_hash, async { Ok(()) })
                .await
                .expect("the bytes are stored");
            stored.push(content_hash);
        }
        let [referenced, orphaned] = <[ContentHash; 2]>::try_from(stored).expect("two stored");
        write_payload_reference(&store.writer, store.session_id, &referenced).await;

        let mut pass = methods.reaper_pass();
        pass(CancellationToken::new())
            .await
            .expect("the pass succeeds");

        assert!(methods.payloads.object_path_of(&referenced).exists());
        assert!(!methods.payloads.object_path_of(&orphaned).exists());
    }
}

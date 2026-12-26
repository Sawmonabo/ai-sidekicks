//! The plan's hand-off the start builds over the session and workspace services, set on the create
//! as its seeding port before the start pass hands it any hand-off a stop left.

use std::path::Path;
use std::sync::{Arc, Weak};

use sidekicks_platforms::Spawner;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::create::hand_off::{HandOffEnding, HandOffSeeding};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;

use crate::daemon::process::providers::Providers;
use crate::daemon::process::session_services::SessionServices;
use crate::hand_over::TranscriptFileWriter;
use crate::plan_verdict::hand_off::{PlanHandOff, PlanHandOffDeps};
use crate::plan_verdict::seed::writer_vocabulary::WriterVocabularyReader;

/// Builds the plan's hand-off over `session`, `creation` and the providers' table and accounts,
/// writing transcript files under `data_folder`, and sets it on `creation` as its seeding port,
/// held only weakly there, so the caller keeps the answer for the daemon's life.
pub(super) fn build_plan_hand_off(
    session: &SessionServices,
    creation: &Arc<SessionCreation>,
    reads: &Arc<DatabaseReadPool>,
    read_damaged_from_sequence: &Arc<DamagedFromSequenceReader>,
    providers: &Providers,
    data_folder: &Path,
    spawner: Spawner,
) -> Arc<PlanHandOff> {
    let plan_hand_off = Arc::new(PlanHandOff::new(PlanHandOffDeps {
        verdicts: Arc::clone(&session.plan_verdicts),
        creation: Arc::clone(creation),
        queue: Arc::clone(&session.queue),
        spawner,
        transcripts: TranscriptFileWriter::new(
            Arc::clone(reads),
            Arc::clone(read_damaged_from_sequence),
            data_folder.to_path_buf(),
        ),
        names: WriterVocabularyReader::new(
            Arc::clone(reads),
            Arc::clone(&providers.registry),
            Arc::clone(&providers.ports.provider_accounts),
        ),
        reads: Arc::clone(reads),
        providers: Arc::clone(&providers.registry),
        read_damaged_from_sequence: Arc::clone(read_damaged_from_sequence),
    }));
    session
        .changes
        .hand_offs()
        .register(Arc::downgrade(&plan_hand_off) as Weak<dyn HandOffEnding>)
        .expect("the start sets the plan withdrawal port once");
    creation
        .set_hand_off_seeding(Arc::downgrade(&plan_hand_off) as Weak<dyn HandOffSeeding>)
        .expect("the start sets the create's seeding port once");
    plan_hand_off
}

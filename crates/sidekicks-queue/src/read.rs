//! Short queue reads keep the caller's error type. Admission and settlement
//! take a fresh reading after a hold or a provider handoff.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord};
use sidekicks_session::run::read::read_run_through;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use crate::error::QueueError;

/// Look up an already selected item by its own id, including a private opening.
pub(crate) async fn item<Failure>(
    pool: &DatabaseReadPool,
    id: QueueItemId,
) -> Result<Option<QueueItemRecord>, Failure>
where
    Failure: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    pool.read(ReadLength::Short, move |reader| -> Result<_, Failure> {
        Ok(QueueItemReader::new(reader).get(&id)?)
    })
    .await
}

/// Read the run's waiting messages in queue order, excluding workflow openings.
pub(crate) async fn public_waiting<Failure>(
    pool: &DatabaseReadPool,
    run_id: RunId,
) -> Result<Vec<QueueItemRecord>, Failure>
where
    Failure: From<DatabaseReadError> + From<rusqlite::Error> + Send + 'static,
{
    pool.read(ReadLength::Short, move |reader| -> Result<_, Failure> {
        Ok(QueueItemReader::new(reader).public_waiting_for_run(&run_id)?)
    })
    .await
}

/// Return the run's state, leaving a missing run distinct from an ended one.
pub(crate) async fn run_state(
    pool: &DatabaseReadPool,
    run_id: RunId,
) -> Result<Option<RunState>, QueueError> {
    Ok(read_run_through::<QueueError>(pool, run_id)
        .await?
        .map(|run| run.state))
}

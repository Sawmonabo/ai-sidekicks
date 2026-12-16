//! Reads for the run page, its step panel, the runs table and the runs needing someone.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::provider::settings::ProviderPlanWord;
use sidekicks_contracts::workflow::run::list::WorkflowRunListResponse;
use sidekicks_contracts::workflow::run::records::{
    WorkflowRunAttentionList, WorkflowRunList, WorkflowRunRead,
};
use sidekicks_contracts::workflow::run::step::methods::{WorkflowStepOutputList, WorkflowStepRead};
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use super::responses::{attention_response, read_response, summary};
use super::{WorkflowRunStore, WorkflowRunStoreError};
use crate::runs::attention::{
    WorkflowRunAttentionError, WorkflowRunAttentionList as AttentionReader,
};
use crate::runs::spent_account::UnlabeledSpentAccount;
use crate::runs::step_payload::{WorkflowStepPayloadError, WorkflowStepPayloadReader};

/// Provider names and plan words, supplied by the owner of the installed drivers.
pub(crate) type ProviderWords =
    dyn Fn(&str) -> Option<(&'static str, Vec<ProviderPlanWord>)> + Send + Sync;

/// Registers history, attention and live reads, failing on a duplicate method.
pub fn register_run_reads(
    builder: &mut MethodRegistryBuilder,
    pool: Arc<DatabaseReadPool>,
    provider_words: Arc<ProviderWords>,
    engine: &Arc<crate::engine::WorkflowEngine>,
    triggers: &crate::triggers::WorkflowTriggers,
    session_exists: crate::subscription::SessionExists,
) -> Result<(), RegistrationError> {
    crate::subscription::register(
        builder,
        engine,
        &triggers.followers,
        Arc::clone(&provider_words),
        session_exists,
    )?;
    let run_pool = Arc::clone(&pool);
    let run_words = Arc::clone(&provider_words);
    builder.register::<WorkflowRunRead, _>(move |request, _| {
        let pool = Arc::clone(&run_pool);
        let words = Arc::clone(&run_words);
        async move {
            Ok(pool
                .read(ReadLength::Long, move |connection| {
                    let record = WorkflowRunStore::new(connection).read(request.workflow_run_id)?;
                    read_response(record, &*words)
                })
                .await?)
        }
        .boxed()
    })?;
    let list_pool = Arc::clone(&pool);
    builder.register::<WorkflowRunList, _>(move |request, _| {
        let pool = Arc::clone(&list_pool);
        async move {
            Ok(pool
                .read(ReadLength::Long, move |connection| {
                    let page = WorkflowRunStore::new(connection).page(&request)?;
                    Ok::<_, ReadError>(WorkflowRunListResponse {
                        runs: page
                            .runs
                            .into_iter()
                            .map(summary)
                            .collect::<Result<_, _>>()?,
                        next_cursor: page.next_cursor,
                        total_count: page.total_count,
                    })
                })
                .await?)
        }
        .boxed()
    })?;
    let output_pool = Arc::clone(&pool);
    builder.register::<WorkflowStepOutputList, _>(move |request, _| {
        let pool = Arc::clone(&output_pool);
        async move {
            Ok(pool
                .read(ReadLength::Long, move |connection| {
                    WorkflowRunStore::new(connection)
                        .outputs(request.workflow_run_id)
                        .map_err(ReadError::from)
                })
                .await?)
        }
        .boxed()
    })?;
    let step_pool = Arc::clone(&pool);
    builder.register::<WorkflowStepRead, _>(move |request, _| {
        let pool = Arc::clone(&step_pool);
        async move {
            Ok(pool
                .read(ReadLength::Short, move |connection| {
                    WorkflowStepPayloadReader::new(connection)
                        .read(&request)
                        .map_err(ReadError::from)
                })
                .await?)
        }
        .boxed()
    })?;
    builder.register::<WorkflowRunAttentionList, _>(move |_, _| {
        let pool = Arc::clone(&pool);
        let words = Arc::clone(&provider_words);
        async move {
            Ok(pool
                .read(ReadLength::Long, move |connection| {
                    let list = AttentionReader::new(connection).read()?;
                    attention_response(list, &*words)
                })
                .await?)
        }
        .boxed()
    })
}

/// A read that could not answer from the committed rows.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReadError {
    /// The read pool closed or could not open a connection.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A filtered list, run or step row could not be read.
    #[error(transparent)]
    Run(#[from] WorkflowRunStoreError),
    /// The requested step payload could not be read.
    #[error(transparent)]
    Step(#[from] WorkflowStepPayloadError),
    /// Pending waits could not be grouped for attention.
    #[error(transparent)]
    Attention(#[from] WorkflowRunAttentionError),
    /// A spent account did not carry the information for its label.
    #[error(transparent)]
    Account(#[from] UnlabeledSpentAccount),
    /// A committed row omitted a value its status requires.
    #[error("inconsistent stored workflow run: {0}")]
    Invalid(&'static str),
}

impl From<ReadError> for HandlerError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Run(WorkflowRunStoreError::Session(session)) => {
                Self::Refused(session_not_found(&session))
            }
            ReadError::Run(WorkflowRunStoreError::NotFound(missing))
            | ReadError::Step(WorkflowStepPayloadError::NotFound(missing)) => {
                Self::Refused(missing.into())
            }
            ReadError::Run(WorkflowRunStoreError::CursorUnresolvable(cursor))
            | ReadError::Step(WorkflowStepPayloadError::CursorUnresolvable(cursor)) => {
                Self::Refused(cursor.into())
            }
            other @ (ReadError::Pool(_)
            | ReadError::Run(WorkflowRunStoreError::Database(_))
            | ReadError::Step(WorkflowStepPayloadError::Database(_))
            | ReadError::Attention(_)
            | ReadError::Account(_)
            | ReadError::Invalid(_)) => Self::Internal(Box::new(other)),
        }
    }
}

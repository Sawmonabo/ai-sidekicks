//! A person's control of a run also covers the workflows its steps called.

use std::sync::LazyLock;

use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::approval::ApprovalDecision;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowVersionId;
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunCancelRequest, WorkflowRunCancelResponse, WorkflowRunResumeVersionRepin,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::{WorkflowRunControlError, WorkflowRunControls};
use crate::engine::chain::chain_wait_id;
use crate::engine::ports::PortError;
use crate::runs::record::{
    chain_question_waiting_condition, finished_run_condition, parked_run_condition,
};

static DESCENDANTS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH RECURSIVE family(id) AS (
        SELECT ?1 UNION ALL
        SELECT child.id FROM family
          JOIN workflow_runs AS child ON child.parent_step_json IS NOT NULL
            AND json_extract(child.parent_step_json, '$.workflowRunId') = family.id
    )
    SELECT run.id FROM family JOIN workflow_runs AS run ON run.id = family.id
    WHERE run.id <> ?1 AND NOT {finished} AND (?2 = 0 OR {parked})
    ORDER BY run.started_at, run.id",
        finished = finished_run_condition("run"),
        parked = parked_run_condition("run")
    )
});

static STOPPED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run.id FROM workflow_runs AS run
       JOIN workflow_gate_resolutions AS answer
         ON answer.workflow_run_id = run.chain_root_run_id AND answer.node_id IS NULL
      WHERE run.session_id = ?1 AND answer.outcome = ?2 AND NOT {finished}
      ORDER BY run.started_at, run.id",
        finished = finished_run_condition("run")
    )
});

static LAST_WAIT_CLOSED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT root.id, root.session_id FROM workflow_runs AS run
       JOIN workflow_runs AS root ON root.id = run.chain_root_run_id
      WHERE run.id = ?1 AND root.chain_kept_going = 0 AND NOT {waiting}",
        waiting = chain_question_waiting_condition("root.id")
    )
});

impl WorkflowRunControls {
    /// Cancels the parent first so it cannot start another call, then drains its active children.
    pub(crate) async fn cancel_family(
        &self,
        request: WorkflowRunCancelRequest,
    ) -> Result<WorkflowRunCancelResponse, HandlerError> {
        let run = request.workflow_run_id;
        let response = self.cancel(run, request.reason.clone()).await?;
        loop {
            let children = self.descendants(run, false).await?;
            if children.is_empty() {
                break;
            }
            if self
                .cancel_remaining(children, request.reason.clone())
                .await?
                .is_empty()
            {
                break;
            }
        }
        self.close_chain_card(run)
            .await
            .map_err(HandlerError::Internal)?;
        Ok(response)
    }

    /// Resumes each parked child on its own pinned version. A re-pin belongs to the parent alone.
    pub(crate) async fn resume_family(
        &self,
        run: WorkflowRunId,
        repin: Option<WorkflowRunResumeVersionRepin>,
    ) -> Result<Option<WorkflowVersionId>, WorkflowRunControlError> {
        let children = self.descendants(run, true).await?;
        let has_repin = repin.is_some();
        let previous = match self.resume(run, repin).await {
            Ok(version) => version,
            Err(WorkflowRunControlError::Refused(refusal))
                if !has_repin
                    && !children.is_empty()
                    && refusal.code == RefusalCode::WorkflowRunResumeNotParked =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        for child in children {
            match self.resume(child, None).await {
                Ok(_) => {}
                Err(WorkflowRunControlError::Refused(refusal))
                    if matches!(
                        refusal.code,
                        RefusalCode::WorkflowRunResumeNotParked | RefusalCode::WorkflowRunNotFound
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(previous)
    }

    async fn descendants(
        &self,
        run: WorkflowRunId,
        parked_only: bool,
    ) -> Result<Vec<WorkflowRunId>, WorkflowRunControlError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&DESCENDANTS)?;
                let children = statement
                    .query_map(params![run.text().as_str(), parked_only], |row| {
                        text_column(row, 0, |text| WorkflowRunId::new(&text))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(children)
            })
            .await
    }

    /// A stop saved just before shutdown still precedes any reload that could run more work.
    pub(crate) async fn finish_chain_stops(
        &self,
        session: SessionId,
    ) -> Result<(), WorkflowRunControlError> {
        let runs = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&STOPPED)?;
                let runs = statement
                    .query_map(
                        [
                            session.text().as_str(),
                            <&'static str>::from(ApprovalDecision::Rejected),
                        ],
                        |row| text_column(row, 0, |text| WorkflowRunId::new(&text)),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, WorkflowRunControlError>(runs)
            })
            .await?;
        self.cancel_remaining(runs, None).await?;
        Ok(())
    }

    async fn close_chain_card(&self, run: WorkflowRunId) -> Result<(), PortError> {
        let card = self
            .pool
            .read(ReadLength::Short, move |connection| {
                Ok::<_, PortError>(
                    connection
                        .prepare_cached(&LAST_WAIT_CLOSED)?
                        .query_row([run.text().as_str()], |row| {
                            Ok((
                                text_column(row, 0, |text| WorkflowRunId::new(&text))?,
                                text_column(row, 1, |text| SessionId::new(&text))?,
                            ))
                        })
                        .optional()?,
                )
            })
            .await?;
        if let Some((root, session)) = card {
            for result in self
                .cards
                .withdraw(session, vec![chain_wait_id(&root)])
                .await?
            {
                result?;
            }
        }
        Ok(())
    }
}

//! A person's control of a run also covers the workflows its steps called.

use std::sync::LazyLock;

use rusqlite::params;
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
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::{WorkflowRunControlError, WorkflowRunControls};
use crate::runs::record::{finished_run_condition, parked_run_condition};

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

impl WorkflowRunControls {
    /// Cancels the parent first so it cannot start another call, then drains its active children.
    pub(crate) async fn cancel_family(
        &self,
        request: WorkflowRunCancelRequest,
        cancel: Option<&AppendCancellation>,
    ) -> Result<WorkflowRunCancelResponse, HandlerError> {
        let run = request.workflow_run_id;
        let response = self.cancel(run, request.reason.clone(), cancel).await?;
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
        Ok(response)
    }

    /// Resumes each parked child on its own pinned version. A re-pin belongs to the parent alone.
    pub(crate) async fn resume_family(
        &self,
        run: WorkflowRunId,
        repin: Option<WorkflowRunResumeVersionRepin>,
        mut cancel: Option<&AppendCancellation>,
    ) -> Result<Option<WorkflowVersionId>, WorkflowRunControlError> {
        let children = self.descendants(run, true).await?;
        let has_repin = repin.is_some();
        let previous = match self.resume(run, repin, cancel).await {
            Ok(version) => {
                // Once one resume is accepted, finish the entire family.
                cancel = None;
                version
            }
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
            match self.resume(child, None, cancel).await {
                Ok(_) => cancel = None,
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
}

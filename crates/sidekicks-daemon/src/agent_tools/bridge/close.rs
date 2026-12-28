//! Only the requested conversation is stopped or closed. Ending a wait or the caller's
//! own turn has no effect on its children.

use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_session::agent_tree::sweep::stops::{StopAnswer, stop_child_run};
use sidekicks_session::agent_tree::{ChildRunScope, live_child_runs};
use sidekicks_session::queue_store::bridge::BridgeHandleCloseReason;
use sidekicks_std::settle_all::DescribeEach;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::handles::close_bridge_handle;
use super::{AgentBridge, BridgeResult, Peer};

#[derive(Debug, thiserror::Error)]
#[error("{}. {}. The handle remains open.", confirmed(*.stopped), DescribeEach(.reasons))]
struct StopFailures {
    stopped: usize,
    reasons: Vec<String>,
}

/// What a stop or close achieved on the selected handle.
pub(super) enum StopOutcome {
    Stopped,
    Idle,
    Closed,
    Canceled,
}

#[derive(Debug, thiserror::Error)]
#[error("{}. Closing the handle failed. {source}", confirmed(*.stopped))]
struct CloseFailure {
    stopped: usize,
    source: CallbackToolPortError,
}

impl StopFailures {
    // Only a wholly unissued request is a refusal. Earlier receipts and
    // failures belong to the caller even when the next action loses authority.
    fn canceled(mut self, unissued: usize) -> BridgeResult<StopOutcome> {
        if self.stopped == 0 && self.reasons.is_empty() {
            return Ok(StopOutcome::Canceled);
        }
        self.reasons.push(match unissued {
            0 => "The call ended before the handle could close".to_owned(),
            1 => "The call ended before the last stop was sent".to_owned(),
            count => format!("The call ended before the last {count} stops were sent"),
        });
        Err(self.into())
    }
}

fn confirmed(stopped: usize) -> String {
    match stopped {
        0 => "No stops were confirmed".to_owned(),
        1 => "Stopped one run".to_owned(),
        count => format!("Stopped {count} runs"),
    }
}

impl AgentBridge {
    async fn live_runs(&self, peer: &Peer) -> BridgeResult<Vec<RunId>> {
        let session = peer.session_id;
        let agent = peer.handle.bridged_agent_id;
        let bound = self.bound(session);
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, CallbackToolPortError>(live_child_runs(
                    reader,
                    session,
                    agent,
                    bound,
                    ChildRunScope::Bridge,
                )?)
            })
            .await
    }

    /// Stop queued follow-ups before their parent can release them. Each stop
    /// and the final close need the caller's grant until accepted. A failure
    /// leaves earlier stops in force and the handle open for inspection.
    pub(super) async fn stop(
        &self,
        peer: &Peer,
        close: bool,
        cancel: &AppendCancellation,
    ) -> BridgeResult<StopOutcome> {
        let mut report = StopFailures {
            stopped: 0,
            reasons: Vec::new(),
        };

        let service = self
            .interventions
            .upgrade()
            .ok_or("the daemon has stopped")?;
        let actor = InterventionActor::Daemon(DaemonInterventionActor::Value);
        let mut runs = self.live_runs(peer).await?.into_iter();
        while let Some(run) = runs.next() {
            match stop_child_run(&self.reads, &service, run, &actor, Some(cancel.clone())).await {
                StopAnswer::Stopped(_) => report.stopped += 1,
                StopAnswer::StoppedWithCleanupFailure(_) => {
                    report.stopped += 1;
                    report
                        .reasons
                        .push("Releasing resources after a stop failed".to_owned());
                }
                StopAnswer::Canceled => return report.canceled(1 + runs.len()),
                StopAnswer::AlreadyEnded => {}
                StopAnswer::Retryable(error) | StopAnswer::Failed(error) => {
                    report.reasons.push(error);
                }
            }
        }
        if !report.reasons.is_empty() {
            return Err(report.into());
        }
        if !close {
            return Ok(if report.stopped == 0 {
                StopOutcome::Idle
            } else {
                StopOutcome::Stopped
            });
        }
        match self.close(peer, cancel).await {
            Ok(true) => Ok(StopOutcome::Closed),
            Ok(false) => report.canceled(0),
            Err(source) => Err(CloseFailure {
                stopped: report.stopped,
                source,
            }
            .into()),
        }
    }

    // After release, the daemon owns the close through the handle write.
    async fn close(&self, peer: &Peer, cancel: &AppendCancellation) -> BridgeResult<bool> {
        let admission = self.queue()?.admission();
        let Some(_transition) = admission
            .release_bridge(peer.session_id, peer.handle.bridged_agent_id, cancel)
            .await?
        else {
            return Ok(false);
        };
        close_bridge_handle(
            &self.writer,
            peer.session_id,
            peer.handle.number,
            BridgeHandleCloseReason::CallerClosed,
            &WireInstant::now(),
        )
        .await?;
        Ok(true)
    }
}

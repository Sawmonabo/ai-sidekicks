//! A bounded wait watches the log before it reads the run, so a fast completion cannot slip
//! between the read and the subscription. A person's steer is reported once, before the answer.

use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Duration;

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_agent::tools::bridge::AGENT_WAIT_MAX;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_session::agent_tree::read::head::read_run_final_message;
use sidekicks_session::queue_store::{QueueItemReader, RecordedQueueItemState};
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::events::session::read::readable_event_sql;
use tokio::sync::watch;

use super::{AgentBridge, BridgeResult, Peer};

static READ_STEER: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT e.sequence, json_extract(e.payload, '$.message') FROM session_events AS e
     JOIN agent_bridge_handles AS h ON h.session_id = e.session_id AND h.number = @number
     WHERE e.session_id = @session_id AND e.run_id = @run_id AND e.sequence > h.reported_sequence
       AND e.type = '{}' AND {} ORDER BY e.sequence LIMIT 1",
        SessionEventType::UserMessageSent.as_str(),
        readable_event_sql("e")
    )
});

static READ_OUTPUT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT
      (SELECT json_extract(e.payload, '$.providerFailureDetail') FROM session_events AS e
        WHERE e.session_id = @session_id AND e.run_id = @run_id AND e.type = '{}' AND {}
        ORDER BY e.sequence DESC LIMIT 1),
      (SELECT json_extract(e.payload, '$.actor') FROM session_events AS e
        WHERE e.session_id = @session_id AND e.run_id = @run_id AND e.type = '{}' AND {}
        ORDER BY e.sequence DESC LIMIT 1),
      EXISTS (SELECT 1 FROM queue_items WHERE target_run_id = @run_id
        AND json_type(payload, '$.bridgeTask.outputSchema') = 'object')",
        SessionEventType::AgentRunFailed.as_str(),
        readable_event_sql("e"),
        SessionEventType::AgentInterventionApplied.as_str(),
        readable_event_sql("e")
    )
});

struct WaitGuard(Option<watch::Sender<usize>>);

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if let Some(waits) = self.0.take() {
            waits.send_modify(|count| *count -= 1);
        }
    }
}

impl AgentBridge {
    /// A queued steer stays available for the agent if the bounded wait expires.
    pub(super) async fn wait_for_delivery(
        &self,
        session_id: SessionId,
        id: QueueItemId,
    ) -> BridgeResult<bool> {
        let mut changes = self.log.change_count(&session_id);
        let delivered = async {
            loop {
                changes.borrow_and_update();
                let item = self
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, CallbackToolPortError>(QueueItemReader::new(reader).get(&id)?)
                    })
                    .await?
                    .ok_or("the queued message is missing")?;
                match item.state {
                    RecordedQueueItemState::Admitted => {
                        return Ok::<_, CallbackToolPortError>(true);
                    }
                    RecordedQueueItemState::Queued => changes.changed().await?,
                    RecordedQueueItemState::Superseded
                    | RecordedQueueItemState::Canceled
                    | RecordedQueueItemState::NotDelivered { .. }
                    | RecordedQueueItemState::HandedBack { .. } => {
                        return Err("the agent did not take the message".into());
                    }
                }
            }
        };
        wait_within(std::pin::pin!(delivered), AGENT_WAIT_MAX, Some(&self.stop))
            .await
            .unwrap_or(Ok(false))
    }

    /// Answers the current turn, including a question held for the person.
    pub(super) async fn wait(&self, peer: &Peer, seconds: Option<u64>) -> BridgeResult<String> {
        let duration = seconds
            .map_or(AGENT_WAIT_MAX, Duration::from_secs)
            .min(AGENT_WAIT_MAX);
        let waits = lock(&self.callers.0).get(&peer.key()).cloned();
        if let Some(waits) = &waits {
            waits.send_modify(|count| *count += 1);
        }
        let _waiting = WaitGuard(waits);
        let mut changes = self.log.change_count(&peer.session_id);
        let terminal = async {
            loop {
                changes.borrow_and_update();
                let state = self.run_read(peer.run_id).await?.state;
                if state.is_terminal() || state == RunState::WaitingForInput {
                    return Ok::<_, CallbackToolPortError>(state);
                }
                changes.changed().await?;
            }
        };
        let state = wait_within(std::pin::pin!(terminal), duration, Some(&self.stop))
            .await
            .transpose()?
            .unwrap_or(RunState::Running);
        let session = peer.session_id;
        let number = peer.handle.number;
        let run = peer.run_id;
        let bound = self.bound(session);
        let (steer, output, failure, actor, structured) = self.reads.read(ReadLength::Long, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let steer = snapshot.prepare_cached(&READ_STEER)?.query_row(named_params! {
                "@session_id":session.text().as_str(), "@run_id":run.text().as_str(), "@number":i64::from(number), "@read_bound":bound,
            }, |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))).optional()?;
            let output = read_run_final_message(&snapshot, &session, run, bound)?;
            let (failure, actor, structured) = snapshot.prepare_cached(&READ_OUTPUT)?.query_row(named_params! {
                "@session_id":session.text().as_str(), "@run_id":run.text().as_str(), "@read_bound":bound,
            }, |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, bool>(2)?)))?;
            snapshot.commit()?;
            Ok::<_, CallbackToolPortError>((steer, output, failure, actor, structured))
        }).await?;
        if let Some((sequence, words)) = steer {
            self.writer.write(vec![WriteStatement {
                sql: Cow::Borrowed("UPDATE agent_bridge_handles SET reported_sequence = MAX(reported_sequence, ?3) WHERE session_id = ?1 AND number = ?2"),
                bindings: StatementBindings::Positional(vec![
                    session.to_string().into(), i64::from(number).into(), sequence.into(),
                ]),
                expected_row_count: Some(1),
            }]).await?;
            return Ok(format!(
                "The person sent it a message from its row: \"{words}\"."
            ));
        }
        let label = peer.label();
        let output = output.unwrap_or_default();
        Ok(match state {
            RunState::WaitingForInput => format!(
                "{label} asked the person a question and is waiting for their answer. Keep waiting."
            ),
            RunState::Completed if output.is_empty() => {
                format!("{label} finished without an answer.")
            }
            RunState::Completed if structured => format!("{label} finished. Output:\n{output}"),
            RunState::Completed => format!("{label} finished:\n{output}"),
            RunState::Failed => format!(
                "{label} failed: {}. Output so far:\n{output}",
                failure.as_deref().unwrap_or("the provider stopped")
            ),
            RunState::Interrupted | RunState::Stopped if actor.as_deref() == Some("daemon") => {
                format!(
                    "{label} was interrupted by you. It keeps its conversation: agent_message gives it more work, agent_close ends it."
                )
            }
            RunState::Interrupted | RunState::Stopped => format!(
                "{label} was interrupted by the person from its row. It keeps its conversation."
            ),
            RunState::Queued
            | RunState::Starting
            | RunState::Running
            | RunState::WaitingForApproval
            | RunState::Pausing
            | RunState::Paused => format!("{label} is running. Output so far:\n{output}"),
        })
    }
}

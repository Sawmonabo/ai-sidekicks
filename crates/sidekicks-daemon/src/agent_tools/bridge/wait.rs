//! A bounded wait watches the log before it reads the run, so a fast completion cannot slip
//! between the read and the subscription. A person's steer is reported once, before the answer.

use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Duration;

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_agent::tools::bridge::AGENT_WAIT_MAX;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::callback_tool::{CallbackToolResult, CallbackToolStanding};
use sidekicks_session::agent_tree::read::head::{
    read_run_final_message, read_run_structured_output,
};
use sidekicks_session::queue_store::{QueueItemReader, RecordedQueueItemState};
use sidekicks_session::run::read::{RunStateReader, read_run_through};
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::writer::messages::WriteJob;
use sidekicks_store::events::session::read::readable_event_sql;
use tokio::time::Instant;

use super::handler::completed;
use super::{AgentBridge, BridgeResult, HandleKey, Peer};

// A report that reaches its deadline during commit keeps the hold until the writer answers.
static STEER_REPORTS: LazyLock<KeyedLock<HandleKey>> = LazyLock::new(KeyedLock::new);

static READ_STEER: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT e.sequence, json_extract(e.payload, '$.message') FROM session_events AS e
     JOIN agent_bridge_handles AS h ON h.session_id = e.session_id AND h.number = @number
     WHERE e.session_id = @session_id AND e.run_id = @run_id AND h.closed_at IS NULL
       AND e.sequence > h.reported_sequence
       AND json_extract(e.payload, '$.queueItemId') IS NOT NULL
       AND json_extract(e.payload, '$.answersQuestionId') IS NULL
       AND json_extract(e.payload, '$.planMessage') IS NULL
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
      (SELECT closed_at IS NOT NULL FROM agent_bridge_handles
        WHERE session_id = @session_id AND number = @number)",
        SessionEventType::AgentRunFailed.as_str(),
        readable_event_sql("e"),
        SessionEventType::AgentInterventionApplied.as_str(),
        readable_event_sql("e")
    )
});

/// One deadline covers handle lookup, waiting on the run, reading its output and reporting a steer.
#[derive(Clone, Copy)]
pub(super) struct WaitDeadline {
    poll_until: Instant,
    answer_by: Instant,
}

impl WaitDeadline {
    /// Reserve the last tenth for the answer. Zero reads the current result without waiting.
    pub(super) fn from_entry(now: Instant, seconds: Option<u64>) -> Self {
        let duration = seconds
            .map_or(AGENT_WAIT_MAX, Duration::from_secs)
            .min(AGENT_WAIT_MAX);
        let budget = if duration.is_zero() {
            AGENT_WAIT_MAX / 10
        } else {
            duration
        };
        Self {
            poll_until: now + duration.saturating_sub(duration / 10),
            answer_by: now + budget,
        }
    }

    /// Time left for all work, including the final read or delivery receipt.
    pub(super) fn remaining(&self) -> Duration {
        self.answer_by.saturating_duration_since(Instant::now())
    }

    /// Stop waiting for a database read when the answer is due or the daemon stops.
    pub(super) async fn read<T>(
        &self,
        bridge: &AgentBridge,
        work: impl Future<Output = BridgeResult<T>>,
    ) -> BridgeResult<T> {
        wait_within(std::pin::pin!(work), self.remaining(), Some(&bridge.stop))
            .await
            .ok_or("the wait ended before the agent's answer could be read")?
    }
}

impl AgentBridge {
    /// A queued steer stays available for the agent if the bounded wait expires.
    pub(super) async fn wait_for_delivery(
        &self,
        session_id: SessionId,
        id: QueueItemId,
        deadline: WaitDeadline,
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
                    RecordedQueueItemState::NotDelivered {
                        reason:
                            QueueItemNotDeliveredReason::Failed {
                                cause:
                                    QueueItemDeliveryFailureCause::NotReturned
                                    | QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
                                ..
                            },
                    } => {
                        return Err("The provider did not confirm delivery. The agent may have received the message.".into());
                    }
                    RecordedQueueItemState::Superseded
                    | RecordedQueueItemState::Canceled
                    | RecordedQueueItemState::NotDelivered { .. }
                    | RecordedQueueItemState::HandedBack { .. } => {
                        return Err("the agent did not take the message".into());
                    }
                }
            }
        };
        wait_within(
            std::pin::pin!(delivered),
            deadline
                .poll_until
                .saturating_duration_since(Instant::now()),
            Some(&self.stop),
        )
        .await
        .unwrap_or(Ok(false))
    }

    // Only a message from the person's queue can be a steer. Answers stay with the agent
    // that asked the question, even when the person sent their answer through the queue.
    async fn take_steer(
        &self,
        peer: &Peer,
        deadline: &WaitDeadline,
        standing: &CallbackToolStanding,
    ) -> BridgeResult<Option<CallbackToolResult>> {
        let (session, number) = peer.key();
        let run = peer.run_id;
        let bound = self.bound(session);
        let read = async {
            let hold = STEER_REPORTS.acquire(peer.key()).await;
            let steer = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, CallbackToolPortError>(
                        reader
                            .prepare_cached(&READ_STEER)?
                            .query_row(
                                named_params! {
                                    "@session_id": session.text().as_str(),
                                    "@run_id": run.text().as_str(),
                                    "@number": i64::from(number),
                                    "@read_bound": bound,
                                },
                                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                            )
                            .optional()?,
                    )
                })
                .await?;
            Ok((hold, steer))
        };
        let (hold, steer) = deadline.read(self, read).await?;
        let Some((sequence, words)) = steer else {
            return Ok((!standing.is_current()).then(CallbackToolResult::expired));
        };
        // Enqueue only once the words are ready to return. Dropping a pending write cannot
        // withdraw it, so a slow commit must still deliver the words to this caller.
        let claim = WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE agent_bridge_handles SET reported_sequence = ?3
                 WHERE session_id = ?1 AND number = ?2 AND reported_sequence < ?3 AND closed_at IS NULL",
            ),
            bindings: StatementBindings::Positional(vec![
                session.to_string().into(),
                i64::from(number).into(),
                sequence.into(),
            ]),
            expected_row_count: Some(1),
        };
        let job = WriteJob {
            statements: vec![claim],
            events: Vec::new(),
        };
        if !standing.is_current() {
            return Ok(Some(CallbackToolResult::expired()));
        }
        // The writer retains the reporting lock until commit or failure, even
        // when the caller leaves before receiving the answer.
        let mut pending = self
            .writer
            .enqueue(job, Some(Box::new(move |_| drop(hold))))?;
        let committed = wait_within(
            std::pin::Pin::new(&mut pending),
            deadline.remaining(),
            Some(&self.stop),
        )
        .await;
        if let Some(outcome) = committed {
            outcome?;
        } else {
            tokio::spawn(async move {
                if let Err(error) = pending.await {
                    tracing::error!(
                        run_id = %run,
                        error = &error as &(dyn std::error::Error + 'static),
                        "recording a reported steer failed"
                    );
                }
            });
        }
        Ok(Some(completed(format!(
            "The person sent it a message from its row: \"{words}\"."
        ))))
    }

    /// Answers the current turn, including a question held for the person.
    pub(super) async fn wait(
        &self,
        peer: &Peer,
        deadline: WaitDeadline,
        standing: &CallbackToolStanding,
    ) -> BridgeResult<CallbackToolResult> {
        let (session, number) = peer.key();
        let run = peer.run_id;
        let mut changes = self.log.change_count(&session);
        // Subscribe before reading. Each wake catches up from the durable projection,
        // including a result committed before this caller even received its handle.
        let terminal = async {
            loop {
                changes.borrow_and_update();
                let state = read_run_through::<CallbackToolPortError>(&self.reads, run)
                    .await?
                    .ok_or("the peer's run is no longer present")?
                    .state;
                if state.is_terminal() || state == RunState::WaitingForInput {
                    return Ok::<_, CallbackToolPortError>(());
                }
                changes.changed().await?;
            }
        };
        if let Some(duration) = deadline.poll_until.checked_duration_since(Instant::now()) {
            let terminal = std::pin::pin!(terminal);
            tokio::select! {
                biased;
                () = standing.until_lost() => return Ok(CallbackToolResult::expired()),
                result = wait_within(terminal, duration, Some(&self.stop)) => {
                    if let Some(answer) = result {
                        answer?;
                    }
                }
            }
        }
        if let Some(answer) = self.take_steer(peer, &deadline, standing).await? {
            return Ok(answer);
        }
        let bound = self.bound(session);
        let read = self.reads.read(ReadLength::Long, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let state = RunStateReader::new(&snapshot)
                .read_run(&run)?
                .ok_or("the peer's run is no longer present")?
                .state;
            let (failure, actor, closed) = snapshot.prepare_cached(&READ_OUTPUT)?.query_row(
                named_params! {
                    "@session_id": session.text().as_str(),
                    "@run_id": run.text().as_str(),
                    "@number": i64::from(number),
                    "@read_bound": bound,
                },
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )?;
            if closed {
                return Ok::<_, CallbackToolPortError>(None);
            }
            let structured = state == RunState::Completed
                && QueueItemReader::new(&snapshot)
                    .bridge_task(&session, &run)?
                    .is_some_and(|task| task.output_schema.is_some());
            let output = if state == RunState::WaitingForInput {
                None
            } else if structured {
                read_run_structured_output(&snapshot, &session, run, bound)?
            } else {
                read_run_final_message(&snapshot, &session, run, None, bound)?
            };
            snapshot.commit()?;
            Ok(Some((state, output, failure, actor, structured)))
        });
        let result = deadline.read(self, read).await?;
        if !standing.is_current() {
            return Ok(CallbackToolResult::expired());
        }
        let label = peer.label();
        let Some((state, output, failure, actor, structured)) = result else {
            return Ok(completed(format!("{label} was closed.")));
        };
        let output = output.unwrap_or_default();
        Ok(completed(match state {
            RunState::WaitingForInput => format!(
                "{label} asked the person a question and is waiting for their answer. Keep waiting."
            ),
            RunState::Completed if structured && output.is_empty() => {
                format!("{label} finished without the requested structured answer.")
            }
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
                    "{label} was interrupted by you. It keeps its conversation: \
                     agent_message gives it more work, agent_close ends it."
                )
            }
            RunState::Interrupted | RunState::Stopped if actor.is_none() => {
                format!("{label} was stopped. It keeps its conversation.")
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
        }))
    }
}

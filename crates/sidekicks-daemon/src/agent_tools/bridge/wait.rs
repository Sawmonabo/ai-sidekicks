//! A bounded wait watches the log before it reads the run, so a fast completion cannot slip
//! between the read and the subscription. A person's steer is reported once, before the answer.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_agent::tools::bridge::AGENT_WAIT_MAX;
use sidekicks_contracts::event::envelope::EventCategory;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::orchestration::InterruptReason;
use sidekicks_contracts::run::control::StopTrigger;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionType;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason, QueueItemState,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::command::running_set::should_wait_for_child;
use sidekicks_provider::driver::callback_tool::{CallbackToolResult, CallbackToolStanding};
use sidekicks_session::agent_tree::agent_queue_handle;
use sidekicks_session::agent_tree::read::head::{
    read_run_final_message, read_run_structured_output,
};
use sidekicks_session::agent_tree::read::read_child_status;
use sidekicks_session::checkpoints::store::kept::KEPT_CHECKPOINT_SQL;
use sidekicks_session::queue_store::{QUEUE_TARGET_SQL, QueueItemReader, RecordedQueueItemState};
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::RUN_TERMINAL_EVENT_TYPES_SQL;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, optional_text_column,
};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::session::read::readable_event_sql;
use tokio::time::Instant;

use super::handler::completed;
use super::{AgentBridge, BridgeResult, HandleKey, Peer};

// A report that reaches its deadline during commit keeps the hold until the writer answers.
static STEER_REPORTS: LazyLock<KeyedLock<HandleKey>> = LazyLock::new(KeyedLock::new);

// A helper's message keeps its queue even when this run delivers it. Match the person's
// queue as well as the admitting run and advance in admission order, including steers
// that precede their checkpoints.
static ADMITTED_STEERS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT admitted.sequence, json_extract(sent.payload, '$.message') AS words,
                json_extract(sent.payload, '$.firstWords') AS summary
     FROM agent_bridge_handles AS h
     JOIN session_events AS admitted ON admitted.session_id = h.session_id
       AND admitted.sequence > h.reported_sequence AND admitted.type = '{admitted}'
       AND json_extract(admitted.payload, '$.runId') = @run_id
     JOIN queue_items ON queue_items.session_id = h.session_id
       AND queue_items.id = json_extract(admitted.payload, '$.queueItemId')
       AND queue_items.target_run_id = @run_id AND queue_items.state = '{taken}' AND {target}
     JOIN session_events AS sent ON sent.session_id = h.session_id
       AND sent.correlation_id = queue_items.id AND sent.type = '{sent}'
       AND json_extract(sent.payload, '$.queueItemId') = queue_items.id
       AND json_extract(sent.payload, '$.message') = json_extract(queue_items.payload, '$.content')
     LEFT JOIN session_checkpoints AS kept ON kept.session_id = h.session_id
       AND kept.message_sequence = sent.sequence
     WHERE h.session_id = @sessionId AND h.number = @number AND h.closed_at IS NULL
       AND json_extract(sent.payload, '$.answersQuestionId') IS NULL
       AND json_extract(sent.payload, '$.planMessage') IS NULL
       AND {readable_sent} AND {readable_admitted}
       AND (kept.checkpoint_id IS NULL OR (kept.run_id = @run_id AND {kept}))",
        admitted = SessionEventType::AgentQueueItemAdmitted.as_str(),
        taken = <&'static str>::from(QueueItemState::Admitted),
        target = *QUEUE_TARGET_SQL,
        sent = SessionEventType::UserMessageSent.as_str(),
        readable_sent = readable_event_sql("sent"),
        readable_admitted = readable_event_sql("admitted"),
        kept = *KEPT_CHECKPOINT_SQL,
    )
});

static READ_STEER: LazyLock<String> =
    LazyLock::new(|| format!("{} ORDER BY admitted.sequence LIMIT 1", *ADMITTED_STEERS));

// A return to the draft, a rollback or a close can win after the read.
static CLAIM_STEER: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE agent_bridge_handles SET reported_sequence = @sequence
          WHERE session_id = @sessionId AND number = @number AND reported_sequence < @sequence
            AND closed_at IS NULL AND EXISTS (
              SELECT 1 FROM ({} AND admitted.sequence = @sequence)
              WHERE words = @words AND summary = @summary)",
        *ADMITTED_STEERS
    )
});

// An interrupt that finds a run already ended can still record a verdict. Only one
// issued against the preceding version and resolved before this end can explain it.
// A continued run can have an older answer. Read the latest opening after the previous
// interruption. An absent or unreadable opening never admits an older turn's report.
static READ_OUTPUT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH prior AS (
           SELECT MAX(sequence) AS interrupted_at FROM session_events
            WHERE session_id = @session_id AND run_id = @run_id AND run_version < @version
              AND type = '{interrupted}'
         )
     SELECT h.closed_at IS NOT NULL, json_extract(ended.payload, '$.providerFailureDetail'),
       json_extract(ended.payload, '$.trigger'), json_extract(ended.payload, '$.previousState'),
       COUNT(i.id) = 1 AND i.device_id IS NOT NULL,
       COUNT(i.id) = 1 AND json_type(i.payload, '$.undoKey') IS NOT NULL,
       prior.interrupted_at IS NOT NULL,
       CASE WHEN ended.type = '{interrupted}' OR prior.interrupted_at IS NOT NULL THEN (
         SELECT CASE WHEN {readable_start} THEN started.turn_number END
           FROM session_events AS started
          WHERE started.session_id = @session_id AND started.run_id = @run_id
            AND started.category = '{lifecycle}' AND started.type = '{started}'
            AND started.sequence > COALESCE(prior.interrupted_at, 0)
            AND (ended.sequence IS NULL OR started.sequence < ended.sequence)
          ORDER BY started.turn_number DESC LIMIT 1
       ) END
     FROM agent_bridge_handles AS h
     CROSS JOIN prior
     LEFT JOIN session_events AS ended ON ended.session_id = h.session_id
       AND ended.run_id = @run_id AND ended.run_version = @version
       AND ended.category = '{lifecycle}' AND ended.type IN ({terminal}) AND {readable_end}
     LEFT JOIN interventions AS i ON ended.type = '{interrupted}'
       AND i.target_run_id = ended.run_id AND i.expected_run_version + 1 = ended.run_version
       AND i.type = '{interrupt}' AND EXISTS (
         SELECT 1 FROM session_events AS verdict
          WHERE verdict.session_id = h.session_id AND verdict.target_run_id = i.target_run_id
            AND verdict.type IN ('{applied}', '{degraded}') AND verdict.sequence < ended.sequence
            AND json_extract(verdict.payload, '$.interventionId') = i.id AND {readable_verdict})
     WHERE h.session_id = @session_id AND h.number = @number
     GROUP BY h.session_id, h.number",
        lifecycle = EventCategory::RunLifecycle.as_str(),
        terminal = *RUN_TERMINAL_EVENT_TYPES_SQL,
        interrupted = SessionEventType::AgentRunInterrupted.as_str(),
        started = SessionEventType::AgentTurnStarted.as_str(),
        readable_start = readable_event_sql("started"),
        readable_end = readable_event_sql("ended"),
        interrupt = <&'static str>::from(InterventionType::Interrupt),
        applied = SessionEventType::AgentInterventionApplied.as_str(),
        degraded = SessionEventType::AgentInterventionDegraded.as_str(),
        readable_verdict = readable_event_sql("verdict"),
    )
});

/// One deadline covers handle lookup, waiting on the run, reading its output and reporting a steer.
#[derive(Clone, Copy)]
pub(super) struct WaitDeadline {
    poll_until: Instant,
    answer_by: Instant,
}

struct StopReason {
    words: &'static str,
    step_limit: bool,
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
        let handle = agent_queue_handle(peer.handle.bridged_agent_id);
        let target = handle.clone();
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
                                    "@sessionId": session.text().as_str(),
                                    "@run_id": run.text().as_str(),
                                    "@child_handle": target.as_str(),
                                    "@number": i64::from(number),
                                    "@read_bound": bound,
                                },
                                |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, String>(1)?,
                                        row.get::<_, String>(2)?,
                                    ))
                                },
                            )
                            .optional()?,
                    )
                })
                .await?;
            Ok((hold, steer))
        };
        let read = deadline.read(self, read).await;
        if !standing.is_current() {
            return Ok(Some(CallbackToolResult::expired()));
        }
        let (hold, Some((sequence, words, summary))) = read? else {
            return Ok(None);
        };
        let claim = WriteStatement {
            sql: Cow::Borrowed(&CLAIM_STEER),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session.text().as_str()),
                text_binding("@run_id", run.text().as_str()),
                text_binding("@child_handle", handle.as_str()),
                ("@number".into(), i64::from(number).into()),
                ("@read_bound".into(), self.bound(session).into()),
                ("@sequence".into(), sequence.into()),
                text_binding("@words", &words),
                text_binding("@summary", &summary),
            ]),
            expected_row_count: Some(1),
        };
        // Closing the receiver refuses a late savepoint. A savepoint that already
        // passed can still roll back with its batch, so only commit releases the words.
        let (pass, mut guard) = tokio::sync::oneshot::channel();
        let writer = Arc::clone(&self.writer);
        let grant = standing.clone();
        let mut pending = Box::pin(async move {
            writer
                .write_and_read(
                    vec![claim],
                    Some(Box::new(move |_| drop(hold))),
                    move |_, _| {
                        if grant.is_current() && pass.send(()).is_ok() {
                            Ok(())
                        } else {
                            Err(rusqlite::Error::QueryReturnedNoRows)
                        }
                    },
                )
                .await
        });
        let remaining = deadline.remaining();
        let outcome = if remaining.is_zero() {
            None
        } else {
            wait_within(pending.as_mut(), remaining, Some(&self.stop)).await
        };
        guard.close();
        let settling = outcome.is_none() && guard.try_recv().is_ok();
        if settling {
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
        if !standing.is_current() {
            return Ok(Some(CallbackToolResult::expired()));
        }
        match outcome {
            Some(Ok(())) => {}
            Some(Err(WriteError::Refused { .. })) => return Ok(None),
            Some(Err(error)) => return Err(error.into()),
            None if settling => {
                return Ok(Some(completed(
                    "The person sent it a message from its row. The wait ended before the \
                     service confirmed the report."
                        .into(),
                )));
            }
            None => {
                return Err("the wait ended before the agent's message could be confirmed".into());
            }
        }
        let words = if words.trim().is_empty() {
            summary
        } else {
            words
        };
        Ok(Some(completed(format!(
            "The person sent it a message from its row: \"{words}\"."
        ))))
    }

    /// Answers the current turn, including a question held for the person.
    pub(super) async fn wait(
        &self,
        caller: RunId,
        peer: &Peer,
        deadline: WaitDeadline,
        standing: &CallbackToolStanding,
    ) -> BridgeResult<CallbackToolResult> {
        let (session, number) = peer.key();
        let run = peer.run_id;
        // Subscribe before reading. Each wake catches up from the durable projection,
        // including a result committed before this caller even received its handle.
        let terminal = async {
            let mut changes = self.log.change_count(&session);
            let mut control =
                self.running
                    .prepare_bridge_wait(session, caller, run, deadline.poll_until);
            let current = || standing.is_current() && !self.stop.is_cancelled();
            let needs_wait = || async {
                let (state, _) = self
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, CallbackToolPortError>(read_child_status(reader, session, run)?)
                    })
                    .await?
                    .ok_or("the peer's run is no longer present")?;
                Ok::<_, CallbackToolPortError>(should_wait_for_child(state) && current())
            };
            changes.borrow_and_update();
            if !needs_wait().await? {
                return Ok::<_, CallbackToolPortError>(false);
            }
            let settled = async {
                loop {
                    changes.changed().await?;
                    if !needs_wait().await? {
                        return Ok(false);
                    }
                }
            };
            tokio::select! {
                biased;
                released = control.released(current) => Ok(released),
                result = settled => result,
            }
        };
        let mut released = false;
        if let Some(duration) = deadline.poll_until.checked_duration_since(Instant::now())
            && !duration.is_zero()
        {
            let terminal = std::pin::pin!(terminal);
            tokio::select! {
                biased;
                () = standing.until_lost() => return Ok(CallbackToolResult::expired()),
                result = wait_within(terminal, duration, Some(&self.stop)) => {
                    if let Some(answer) = result {
                        released = answer?;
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
            let (state, version) = read_child_status(&snapshot, session, run)?
                .ok_or("the peer's run is no longer present")?;
            let (closed, failure, stopped, continued, turn) =
                snapshot.prepare_cached(&READ_OUTPUT)?.query_row(
                    named_params! {
                        "@session_id": session.text().as_str(),
                        "@run_id": run.text().as_str(),
                        "@number": i64::from(number),
                        "@version": version,
                        "@read_bound": bound,
                    },
                    |row| {
                        Ok((
                            row.get::<_, bool>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            stop_reason(row, state)?,
                            row.get::<_, bool>(6)?,
                            optional_safe_int_column::<1>(row, 7)?,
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
            let step_limit = stopped.as_ref().is_some_and(|stop| stop.step_limit);
            let answer = if structured || step_limit {
                read_run_structured_output(&snapshot, &session, run, bound)?
            } else {
                None
            };
            let output = if structured || answer.is_some() {
                answer
            } else if matches!(state, RunState::Queued | RunState::WaitingForInput)
                || (stopped.is_some() && !step_limit)
                || ((continued || step_limit) && turn.is_none())
            {
                None
            } else {
                read_run_final_message(&snapshot, &session, run, turn, bound)?
            };
            snapshot.commit()?;
            Ok(Some((state, output, failure, stopped, structured)))
        });
        let result = deadline.read(self, read).await?;
        if !standing.is_current() {
            return Ok(CallbackToolResult::expired());
        }
        let label = peer.label();
        let Some((state, output, failure, stopped, structured)) = result else {
            return Ok(completed(format!("{label} was closed.")));
        };
        let output = output.unwrap_or_default();
        Ok(completed(match state {
            RunState::WaitingForInput => {
                let next = if released { "" } else { " Keep waiting." };
                format!(
                    "{label} asked the person a question and is waiting for their answer.{next}"
                )
            }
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
            RunState::Interrupted | RunState::Stopped => {
                let stop = stopped.expect("each stopped or interrupted run has a status");
                let mut status = format!("{label} {}. It keeps its conversation.", stop.words);
                if !output.trim().is_empty() {
                    status.push('\n');
                    status.push_str(&output);
                }
                status
            }
            RunState::Queued
            | RunState::Starting
            | RunState::Running
            | RunState::WaitingForApproval
            | RunState::Pausing
            | RunState::Paused => format!(
                "{label} is {}. Output so far:\n{output}",
                Peer::status(state)
            ),
        }))
    }
}

fn stop_reason(row: &rusqlite::Row<'_>, state: RunState) -> rusqlite::Result<Option<StopReason>> {
    let mut step_limit = false;
    let words = match state {
        RunState::Interrupted => match optional_text_column(row, 2, closed_word)? {
            Some(InterruptReason::StepLimit) => {
                step_limit = true;
                "was interrupted at its step limit"
            }
            Some(InterruptReason::SpendLimit) => "was interrupted at the spend limit",
            Some(InterruptReason::WorkflowPhaseCanceled) => {
                "was interrupted when its workflow phase was canceled"
            }
            Some(InterruptReason::DaemonRestart) => "was interrupted when the service restarted",
            Some(InterruptReason::DaemonStop) => "was interrupted when the service stopped",
            None if row.get::<_, bool>(4)? => "was interrupted by the person from its row",
            None if row.get::<_, bool>(5)? => "was interrupted for Undo",
            None => "was interrupted",
        },
        RunState::Stopped => match optional_text_column(row, 2, closed_word)? {
            Some(StopTrigger::TokenLimit) => "stopped at its token limit",
            Some(StopTrigger::DaemonStop) => "was stopped when the service stopped",
            Some(StopTrigger::MessagesRemoved) => {
                "was stopped when its queued messages were removed"
            }
            Some(StopTrigger::TurnTaken) => "was stopped when another turn started",
            Some(StopTrigger::StopAll) | None => {
                if optional_text_column(row, 3, closed_word)? == Some(RunState::Queued) {
                    "was stopped before it started"
                } else {
                    "was stopped"
                }
            }
        },
        RunState::Queued
        | RunState::Starting
        | RunState::Running
        | RunState::WaitingForApproval
        | RunState::WaitingForInput
        | RunState::Pausing
        | RunState::Paused
        | RunState::Completed
        | RunState::Failed => return Ok(None),
    };
    Ok(Some(StopReason { words, step_limit }))
}

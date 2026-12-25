//! Continue only the current run on each row. The end event's id deduplicates a raise
//! racing the notification that its last provider acknowledged the stop.

use std::sync::LazyLock;

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::children::AgentChildRunSteerRequest;
use sidekicks_contracts::run::control::{AgentRunControlResponse, AgentRunResumeRequest};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_session::agent_tree::{agent_queue_handle, latest_child_run};
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, QueueMessageBody};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{read_run_through, safe_run_version};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use super::RunQueue;
use crate::error::QueueError;
use crate::run_lifecycle::ContinueCause;
use crate::send::{QueueSendItem, QueueSendMessage, continue_words};

static LIMITED_RUNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT r.run_id, r.reached_by, n.child_handle, e.id
        FROM runs r
        JOIN session_events e ON e.session_id = r.session_id AND e.run_id = r.run_id
        LEFT JOIN agent_tree_nodes n ON n.own_run_id = r.run_id
        WHERE r.session_id = @session AND r.state = @state
          AND e.type = @ended AND {} AND e.sequence = (
              SELECT MAX(last.sequence) FROM session_events last
              WHERE last.session_id = r.session_id AND last.run_id = r.run_id
                AND last.type = @ended AND {})
          AND json_extract(e.payload, '$.trigger') = @trigger
          AND (@trigger != 'tokenLimit' OR EXISTS (
              SELECT 1 FROM session_events t JOIN session_budgets b ON b.session_id = t.session_id
              WHERE t.session_id = r.session_id AND t.run_id = r.run_id AND t.type = '{}'
                AND t.sequence <= b.tokens_changed_through AND {}))
        ORDER BY r.parent_run_id IS NOT NULL, e.sequence",
        readable_event_sql("e"),
        readable_event_sql("last"),
        SessionEventType::AgentRunTokenLimitReached.as_str(),
        readable_event_sql("t")
    )
});

struct LimitedRun {
    id: RunId,
    handle: Option<ChildHandle>,
    key: ClientUuid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Raised {
    Spend,
    Tokens,
}

impl RunQueue {
    /// Wakes queued starts and continues each row interrupted by the session's spend hold.
    pub async fn continue_spend_limited_runs(
        &self,
        session_id: SessionId,
        device: DeviceId,
    ) -> Result<(), QueueError> {
        self.admission.note_run_change(session_id);
        self.continue_limited(session_id, device, Raised::Spend)
            .await
    }

    /// Starts a new run for each agent whose last run exhausted its token allowance.
    pub async fn continue_token_limited_runs(
        &self,
        session_id: SessionId,
        device: DeviceId,
    ) -> Result<(), QueueError> {
        self.continue_limited(session_id, device, Raised::Tokens)
            .await
    }

    async fn continue_limited(
        &self,
        session_id: SessionId,
        device: DeviceId,
        raised: Raised,
    ) -> Result<(), QueueError> {
        let hold = self.session_lock.hold_session(session_id).await;
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let runs = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let (state, event, trigger) = match raised {
                    Raised::Spend => (
                        RunState::Interrupted,
                        SessionEventType::AgentRunInterrupted,
                        "spendLimit",
                    ),
                    Raised::Tokens => (
                        RunState::Stopped,
                        SessionEventType::AgentRunStopped,
                        "tokenLimit",
                    ),
                };
                let lead = QueueItemReader::new(reader).read_current_lead_run(&session_id)?;
                let mut statement = reader.prepare_cached(&LIMITED_RUNS)?;
                let rows = statement.query_map(
                    named_params! {
                        "@session": session_id.text().as_str(),
                        "@state": <&'static str>::from(state),
                        "@trigger": trigger,
                        "@ended": event.as_str(),
                        "@read_bound": bound,
                    },
                    |row| {
                        Ok((
                            text_column(row, 0, |text| RunId::new(&text))?,
                            optional_text_column(row, 1, closed_word::<ChildRunProvenance>)?,
                            optional_text_column(row, 2, closed_word::<ChildHandle>)?,
                            text_column(row, 3, ClientUuid::new)?,
                        ))
                    },
                )?;
                let mut runs = Vec::new();
                for row in rows {
                    let (id, source, native, key) = row?;
                    let handle = match source {
                        None if lead.as_ref().is_some_and(|lead| lead.run_id == id) => None,
                        Some(ChildRunProvenance::ProviderSubagent) if native.is_some() => native,
                        Some(ChildRunProvenance::BridgeRun) => {
                            let agent = RunAgentReader::new(reader).read_agent(&session_id, &id)?;
                            if latest_child_run(reader, session_id, agent, bound)?
                                .is_none_or(|(current, ..)| current != id)
                            {
                                continue;
                            }
                            Some(agent_queue_handle(agent))
                        }
                        // The step owns its opening, cancellation and continuation, even while held.
                        _ => continue,
                    };
                    runs.push(LimitedRun { id, handle, key });
                }
                Ok::<_, QueueError>(runs)
            })
            .await?;
        if runs.is_empty() {
            return Ok(());
        }
        self.refuse_unchangeable(session_id).await?;
        let mut children = Vec::new();
        let mut waiting_for = Vec::new();
        for run in runs {
            if self.read_saved_item(session_id, &run.key).await?.is_some() {
                continue;
            }
            if let Some(handle) = run.handle {
                if waiting_for.contains(&handle) {
                    continue;
                }
                if !self.read_waiting(run.id).await?.is_empty() {
                    self.lifecycle.settle_ended_run(session_id, run.id);
                } else {
                    children.push(AgentChildRunSteerRequest {
                        session_id,
                        child_handle: handle,
                        content: continue_words(),
                        client_idempotency_key: run.key,
                        replaces_queue_item_id: None,
                    });
                }
            } else {
                let cause = if raised == Raised::Spend {
                    ContinueCause::SpendLimitRaised
                } else {
                    ContinueCause::Send
                };
                waiting_for = self
                    .continue_lead(&hold, run.id, run.key, device.clone(), cause)
                    .await?;
            }
        }
        drop(hold);
        // Native helpers that ended are addressed through a parent turn. The same steer takes a
        // held helper back to its own tool hook and a standalone agent back to its queue.
        for request in children {
            self.steer_child(request, device.clone()).await?;
        }
        Ok(())
    }

    /// The step row's Continue targets this specific end. Other requests follow pause/resume.
    pub async fn continue_step_limited_run(
        &self,
        request: &AgentRunResumeRequest,
        device: DeviceId,
    ) -> Result<Option<AgentRunControlResponse>, QueueError> {
        let run_id = request.target_run_id;
        let Some(run) = read_run_through::<QueueError>(&self.pool, run_id)
            .await?
            .filter(|run| run.state == RunState::Interrupted)
        else {
            return Ok(None);
        };
        let session_id = run.session_id;
        let hold = self.session_lock.hold_session(session_id).await;
        if self
            .admission
            .interrupt_trigger(session_id, run_id)
            .await?
            .as_deref()
            != Some("stepLimit")
        {
            return Ok(None);
        }
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let expected = i64::from(request.expected_run_version);
        let key = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let Some(lead) = QueueItemReader::new(reader).read_current_lead_run(&session_id)?
                else {
                    return Ok::<_, QueueError>(None);
                };
                if lead.run_id != run_id || lead.state != RunState::Interrupted {
                    return Ok(None);
                }
                let sql = format!(
                    "SELECT e.id, json_extract(e.payload,'$.runVersion') FROM session_events e
                WHERE e.session_id=@session AND e.run_id=@run AND e.type=@reached AND {}
                ORDER BY e.sequence DESC LIMIT 1",
                    readable_event_sql("e")
                );
                Ok(reader
                    .prepare_cached(&sql)?
                    .query_row(
                        named_params! {
                            "@session": session_id.text().as_str(),
                            "@run": run_id.text().as_str(),
                            "@reached": SessionEventType::AgentRunStepLimitReached.as_str(),
                            "@read_bound": bound,
                        },
                        |row| Ok((text_column(row, 0, ClientUuid::new)?, row.get::<_, i64>(1)?)),
                    )
                    .optional()?
                    .and_then(|(key, version)| (expected == version).then_some(key)))
            })
            .await?;
        let Some(key) = key else {
            return Ok(None);
        };
        self.refuse_unchangeable(session_id).await?;
        if self.read_saved_item(session_id, &key).await?.is_none() {
            self.continue_lead(&hold, run_id, key, device, ContinueCause::Send)
                .await?;
        }
        Ok(Some(AgentRunControlResponse {
            run_id,
            new_state: run.state,
            run_version: safe_run_version(run.version),
            hold_lost: None,
        }))
    }

    async fn continue_lead(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        key: ClientUuid,
        device_id: DeviceId,
        cause: ContinueCause,
    ) -> Result<Vec<ChildHandle>, QueueError> {
        let session_id = *hold.key();
        let waiting = self.read_waiting(run_id).await?;
        let children = waiting
            .iter()
            .filter_map(|item| item.child_handle.clone())
            .collect();
        if self.admission.is_starting(run_id) {
            return Ok(children);
        }
        self.lifecycle.settle_end(hold, run_id).await?;
        if waiting.iter().any(QueueItemRecord::goes_to_lead) {
            self.lifecycle
                .continue_interrupted_run(hold, run_id, cause)
                .await?;
        } else {
            let (_, provider_account_id, _) =
                self.admission.admit_session_account(session_id).await?;
            let message = QueueSendMessage {
                mentions: Vec::new(),
                item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
                provider_account_id,
                run_config: self.admission.lead_run_config(session_id).await?,
                body: QueueMessageBody::words(continue_words()),
                client_idempotency_key: key,
            };
            self.sends
                .send(hold, QueueSendItem::Message { message, device_id }, None)
                .await?;
        }
        Ok(children)
    }
}

//! Continue only the current run on each row. The end event's id deduplicates a raise
//! racing the notification that its last provider acknowledged the stop.

use std::error::Error;
use std::sync::{Arc, LazyLock};

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::children::AgentChildRunSteerRequest;
use sidekicks_contracts::run::control::{AgentRunControlResponse, AgentRunResumeRequest};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_session::agent_tree::store::read_node;
use sidekicks_session::agent_tree::{agent_queue_handle, child_queue_agent, latest_child_run};
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::queue_store::limits::{
    LimitRelease, PendingLimit, forget_limit_release, request_limit_release,
};
use sidekicks_session::queue_store::{
    QueueItemReader, QueueMessageBody, continue_waiting_statement,
};
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{read_run_through, safe_run_version};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::log_service::SessionAppendRefusal;
use sidekicks_store::events::session::ownership;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use super::RunQueue;
use super::receipts::SendKey;
use crate::error::QueueError;
use crate::read;
use crate::send::{QueueSendItem, QueueSendMessage, SendDestination, SendTarget, continue_words};

static LIMITED_RUNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT r.run_id, r.reached_by, n.child_handle, e.id
        FROM runs r
        JOIN session_events e ON e.session_id = r.session_id AND e.run_id = r.run_id
        LEFT JOIN agent_tree_nodes n ON n.own_run_id = r.run_id
        WHERE r.session_id = @session AND r.state = @state
          AND e.type = @ended AND e.historical=0 AND e.run_version = r.run_version AND {}
          AND e.sequence = (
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
        admission: &Arc<KeyReadHold<'static, SessionId>>,
    ) -> Result<(), QueueError> {
        self.admission.note_run_change(session_id);
        self.continue_limited(session_id, device, Raised::Spend, admission)
            .await
    }

    /// Starts a new run for each agent whose last run exhausted its token allowance.
    pub async fn continue_token_limited_runs(
        &self,
        session_id: SessionId,
        device: DeviceId,
        admission: &Arc<KeyReadHold<'static, SessionId>>,
    ) -> Result<(), QueueError> {
        self.continue_limited(session_id, device, Raised::Tokens, admission)
            .await
    }

    async fn continue_limited(
        &self,
        session_id: SessionId,
        device: DeviceId,
        raised: Raised,
        admission: &Arc<KeyReadHold<'static, SessionId>>,
    ) -> Result<(), QueueError> {
        let (hold, settled) = self.session_lock.hold_settled(session_id).await;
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
                                .is_none_or(|run| !run.can_steer || run.run_id != id)
                            {
                                continue;
                            }
                            Some(agent_queue_handle(agent))
                        }
                        // The step owns its opening and continuation, even while held.
                        _ => continue,
                    };
                    runs.push(LimitedRun { handle, key });
                }
                Ok::<_, QueueError>(runs)
            })
            .await?;
        if runs.is_empty() {
            return Ok(());
        }
        self.refuse_unchangeable(session_id).await?;
        // The limit is already saved. Keep the release even if a previous
        // choice still owns the queue, before selecting any waiting words.
        self.writer
            .write(
                runs.iter()
                    .map(|run| {
                        request_limit_release(session_id, &run.key, &device, run.handle.as_ref())
                    })
                    .collect(),
            )
            .await?;
        match settled {
            Ok(()) => self.settle_limit_releases(&hold, Some(admission)).await,
            Err(QueueError::SettlementPending(_)) => Ok(()),
            Err(error) => Err(error),
        }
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
        // This call names only a run. The regular resume goes through the engine's
        // ownership check, but a step continuation can queue work before entering it.
        let Some(_admission) = ownership::admit::<QueueError>(&self.pool, session_id).await? else {
            return Err(QueueError::Refused(SessionAppendRefusal::ReadOnly.into()));
        };
        // Own this exact end before taking the queue. A concurrent press
        // waits here and then reads the grant the first one may have saved.
        let _end = self.continuing_limits.acquire((run_id, run.version)).await;
        let (hold, settled) = self.session_lock.hold_settled(session_id).await;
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
                    "SELECT ending.id FROM session_events ending
                     JOIN runs r ON r.run_id=ending.run_id AND r.session_id=ending.session_id
                                 AND r.run_version=ending.run_version
                     WHERE ending.session_id=@session AND ending.run_id=@run
                       AND ending.run_version=@version AND ending.type=@interrupted
                       AND {} AND json_extract(ending.payload,'$.trigger')='stepLimit'
                       AND @expected=(
                           SELECT json_extract(e.payload,'$.runVersion') FROM session_events e
                           WHERE e.session_id=@session AND e.run_id=@run AND e.type=@reached
                             AND e.sequence < ending.sequence AND {}
                           ORDER BY e.sequence DESC LIMIT 1)",
                    readable_event_sql("ending"),
                    readable_event_sql("e"),
                );
                let key = reader
                    .prepare_cached(&sql)?
                    .query_row(
                        named_params! {
                            "@session": session_id.text().as_str(),
                            "@run": run_id.text().as_str(),
                            "@version": run.version,
                            "@expected": expected,
                            "@reached": SessionEventType::AgentRunStepLimitReached.as_str(),
                            "@interrupted": SessionEventType::AgentRunInterrupted.as_str(),
                            "@read_bound": bound,
                        },
                        |row| text_column(row, 0, ClientUuid::new),
                    )
                    .optional()?;
                let granted = QueueItemReader::new(reader).requests_continue(run_id)?;
                let Some(key) = key else {
                    return Ok(None);
                };
                let pending = QueueItemReader::new(reader)
                    .pending_limits(session_id, bound)?
                    .into_iter()
                    .find_map(|entry| match entry {
                        PendingLimit::Current(item) if item.key == key => Some(item),
                        PendingLimit::Current(_) | PendingLimit::Expired(_) => None,
                    });
                Ok(Some((key, granted, pending)))
            })
            .await?;
        let Some((key, granted, pending)) = key else {
            return Ok(None);
        };
        self.refuse_unchangeable(session_id).await?;
        let ready = match settled {
            Ok(()) => true,
            Err(QueueError::SettlementPending(_)) => false,
            Err(error) => return Err(error),
        };
        if !granted && pending.is_none() {
            self.writer
                .write(vec![request_limit_release(session_id, &key, &device, None)])
                .await?;
        }
        if ready && !granted {
            let release = pending.unwrap_or_else(|| LimitRelease {
                key: key.clone(),
                device,
                run_id,
                version: run.version,
                handle: None,
                is_stopped: false,
                has_waiting_relay: false,
            });
            // A refused direct press must not turn into a later automatic
            // send. A new press can request this exact end again.
            if let Err(failure) = self.continue_limit_under_hold(hold, release).await {
                if let Err(cleanup) = self.writer.write(vec![forget_limit_release(&key)]).await {
                    return Err(QueueError::Unsettled(Box::new(CleanupFailures::new(
                        failure,
                        vec![cleanup.into()],
                        "withdrawing a refused step continuation",
                    ))));
                }
                return Err(failure);
            }
        }
        Ok(Some(AgentRunControlResponse {
            run_id,
            new_state: run.state,
            run_version: safe_run_version(run.version),
            hold_lost: None,
        }))
    }

    /// Process each end under its queue hold. A later hold after a delayed
    /// receipt or interrupt retries only the ends still outstanding.
    pub(super) async fn settle_limit_releases(
        &self,
        hold: &KeyHold<'_, SessionId>,
        admission: Option<&Arc<KeyReadHold<'static, SessionId>>>,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let (pending, granted) = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let queue = QueueItemReader::new(reader);
                let pending = queue.pending_limits(session_id, bound)?;
                // A release can commit its words and grant just before scheduling
                // fails. Only a still-queued grant for this exact end may retry.
                let granted = match queue.read_current_lead_run(&session_id)? {
                    Some(lead)
                        if lead.state == RunState::Interrupted
                            && queue.requests_continue(lead.run_id)? =>
                    {
                        Some(lead.run_id)
                    }
                    _ => None,
                };
                Ok::<_, QueueError>((pending, granted))
            })
            .await?;
        if pending.is_empty() && granted.is_none() {
            return Ok(());
        }
        // Settlement can run on a read or recovery. Never wait for capture with the
        // queue held. Pass this admission to each send that leaves the queue lock.
        let admission = if let Some(hold) = admission {
            Arc::clone(hold)
        } else {
            let Some(hold) = ownership::admit::<QueueError>(&self.pool, session_id).await? else {
                return Ok(());
            };
            Arc::new(hold)
        };
        if self.admission.reached_limit(session_id).await?.is_some() {
            return Ok(());
        }
        self.refuse_unchangeable(session_id).await?;
        if let Some(run_id) = granted
            && !self.admission.is_starting(run_id)
        {
            self.lifecycle
                .continue_interrupted_run(hold, run_id)
                .await?;
        }
        for request in pending {
            let release = match request {
                PendingLimit::Expired(key) => {
                    self.writer.write(vec![forget_limit_release(&key)]).await?;
                    continue;
                }
                PendingLimit::Current(release) => release,
            };
            // Never queue behind a press or dispatch while holding the session.
            let Ok(end) = self
                .continuing_limits
                .try_acquire((release.run_id, release.version))
            else {
                continue;
            };
            if !self.needs_continue_words(hold, &release).await? {
                continue;
            }
            drop(end);
            self.continue_after_release(session_id, release, Arc::clone(&admission));
        }
        Ok(())
    }

    /// Verify the original target again when dispatch preparation released the lock.
    pub(super) async fn limit_target_is_current(
        &self,
        hold: &KeyHold<'_, SessionId>,
        release: &LimitRelease,
    ) -> Result<bool, QueueError> {
        let session_id = *hold.key();
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let handle = release.handle.clone();
        let run_id = release.run_id;
        let version = release.version;
        let key = release.key.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let pending = QueueItemReader::new(reader).pending_limits(session_id, bound)?;
                let still_pending = pending.iter().any(|entry| {
                    matches!(entry, PendingLimit::Current(item)
                        if item.key == key && item.run_id == run_id
                            && item.version == version && item.handle == handle)
                });
                if !still_pending {
                    return Ok(false);
                }
                let current = if let Some(handle) = handle {
                    if let Some(agent) = child_queue_agent(&handle) {
                        latest_child_run(reader, session_id, agent, bound)?
                            .filter(|run| run.can_steer)
                            .map(|run| run.run_id)
                    } else {
                        read_node(reader, &handle)?
                            .filter(|node| node.session_id == session_id)
                            .map(|node| node.own_run_id)
                    }
                } else {
                    QueueItemReader::new(reader)
                        .read_current_lead_run(&session_id)?
                        .map(|lead| lead.run_id)
                };
                Ok::<_, QueueError>(current == Some(run_id))
            })
            .await
    }

    // A late positive receipt or a compaction can leave no words at all.
    // Read the waiting rows and commit their authorization between hands.
    async fn needs_continue_words(
        &self,
        hold: &KeyHold<'_, SessionId>,
        release: &LimitRelease,
    ) -> Result<bool, QueueError> {
        let session_id = *hold.key();
        let run_id = release.run_id;
        if self.delivery.is_held_for_interrupt(run_id) {
            return Ok(false);
        }
        let decision = self
            .delivery
            .run_between_hands(session_id, async {
                if self.delivery.is_message_kept_for_run(session_id, run_id) {
                    return Ok::<_, QueueError>(None);
                }
                if !self.limit_target_is_current(hold, release).await? {
                    self.writer
                        .write(vec![forget_limit_release(&release.key)])
                        .await?;
                    return Ok(None);
                }
                let waiting = read::public_waiting::<QueueError>(&self.pool, run_id).await?;
                if release.has_waiting_relay
                    && self.lifecycle.helper_input_held(session_id, &waiting)
                {
                    return Ok(None);
                }
                let mut grants = Vec::new();
                for item in waiting {
                    if item.body.as_message().is_none()
                        || (release.handle.is_none() && !item.goes_to_lead())
                    {
                        continue;
                    }
                    grants.push(continue_waiting_statement(run_id, item.id));
                }
                if grants.is_empty() {
                    if release.has_waiting_relay {
                        self.writer.write(vec![release.consume()]).await?;
                        return Ok(None);
                    }
                    return Ok(Some(true));
                }
                grants.push(release.consume());
                self.writer.write(grants).await?;
                Ok(Some(false))
            })
            .await?;
        match decision {
            None => Ok(false),
            Some(true) => Ok(true),
            Some(false) => {
                if release.handle.is_none() && !release.is_stopped {
                    self.lifecycle
                        .continue_interrupted_run(hold, run_id)
                        .await?;
                } else if release.has_waiting_relay {
                    // The owner's opening also needs this session hold. Move the older
                    // input first, after leaving the delivery chain that settlement drains.
                    self.lifecycle.settle_end(hold, run_id).await?;
                } else {
                    self.lifecycle.settle_ended_run(session_id, run_id);
                }
                Ok(false)
            }
        }
    }

    async fn send_limit_continue(
        &self,
        session_id: SessionId,
        release: LimitRelease,
    ) -> Result<(), QueueError> {
        let prepared = self.admission.admit_new_work(session_id).await;
        let hold = self.session_lock.hold_checked(session_id).await?;
        if self.admission.reached_limit(session_id).await?.is_some()
            || !self.needs_continue_words(&hold, &release).await?
        {
            return Ok(());
        }
        let (destination, _) = prepared?;
        let message = QueueSendMessage {
            item_id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id"),
            destination: SendDestination::Prepared(Box::new(destination)),
            run_config: self.admission.lead_run_config(session_id).await?,
            body: QueueMessageBody::words(continue_words()),
            client_idempotency_key: SendKey::internal(mint_client_key()),
        };
        self.sends
            .send(
                &hold,
                QueueSendItem::person(message, release.device.clone()),
                Some(SendTarget::Limit(release)),
            )
            .await?;
        Ok(())
    }

    // Neither dispatch preparation nor provider recovery can hold the queue
    // lock. Reserve this exact end until the caller has rechecked it.
    fn continue_after_release(
        &self,
        session_id: SessionId,
        release: LimitRelease,
        admission: Arc<KeyReadHold<'static, SessionId>>,
    ) {
        let queue = self.this.clone();
        self.releases.spawn(async move {
            let _admission = admission;
            let Some(queue) = queue.upgrade() else { return };
            let Ok(_end) = queue
                .continuing_limits
                .try_acquire((release.run_id, release.version))
            else {
                return;
            };
            let result = match queue.session_lock.hold_checked(session_id).await {
                Ok(hold) => queue.continue_limit_under_hold(hold, release).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "continuing a run after a limit release failed"
                );
            }
        });
    }

    async fn continue_limit_under_hold(
        &self,
        hold: KeyHold<'_, SessionId>,
        release: LimitRelease,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        if self.admission.reached_limit(session_id).await?.is_some()
            || !self.needs_continue_words(&hold, &release).await?
        {
            return Ok(());
        }
        let Some(child_handle) = release.handle.clone() else {
            drop(hold);
            return self.send_limit_continue(session_id, release).await;
        };
        let request = AgentChildRunSteerRequest {
            session_id,
            child_handle,
            content: continue_words(),
            client_idempotency_key: mint_client_key(),
            replaces_queue_item_id: None,
        };
        let key = release.key.clone();
        let result = self
            .steer_under_hold(hold, request, release.device.clone(), Some(release))
            .await;
        // A release grants one continuation on this recipient. A refused
        // route must not keep retrying it in the background.
        if matches!(&result, Err(QueueError::Refused(error))
            if error.code == RefusalCode::AgentChildRunControlRefused)
        {
            self.writer.write(vec![forget_limit_release(&key)]).await?;
        }
        result?;
        Ok(())
    }
}

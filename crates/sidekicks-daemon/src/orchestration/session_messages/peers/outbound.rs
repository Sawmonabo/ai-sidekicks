//! The sender's tool event is the durable copy for a hosted caller. A
//! terminal-only caller keeps its unstored envelope while its daemon lives.

use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::send::PeerMessage;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, TerminalCaller};
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageTarget,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::super::paused::{delivery_append_error, payload_of};
use super::super::waits::delivery_failure;
use super::{
    Binding, Delivery, Endpoint, MessageSource, QueueItemId, RemoteGrant, SendContext,
    SessionMessageService, SessionMessageUpdatedPayload, SessionSendError, State, WriteStatement,
    encode,
};
use super::{PeerReceipt, ReadLength, SessionWaitEnd, peers};

/// The scoped recipient and approved message at the tool's admission boundary.
pub(crate) struct Submission {
    /// The hosted session sharing the calling terminal's delivery and purge lock, if any.
    pub(crate) alias: Option<SessionId>,
    /// Local attachments to stage in request order before reserving the send.
    pub(crate) files: Vec<sidekicks_contracts::free_form_string::FilesystemPath>,
    /// The recipient's computer and channel identity at selection.
    pub(crate) endpoint: Endpoint,
    /// The sign-in whose authorization must survive admission.
    pub(crate) grant: RemoteGrant,
    /// The approved route and prompt, awaiting staged file descriptors.
    pub(crate) message: PeerMessage,
    /// Identifies the exact tool request a retry may reuse.
    pub(crate) digest: String,
    /// Stable id for delivering the reply or waking the original wait.
    pub(crate) reply_id: QueueItemId,
    /// The recipient's id scoped to its computer for the sender's records.
    pub(crate) target: SessionId,
    /// The recipient's name at selection, kept with the sender's event.
    pub(crate) name: String,
    /// The calling hosted run, absent for a terminal invocation.
    pub(crate) run: Option<RunId>,
    /// The original tool call to update or recover.
    pub(crate) tool: ToolCallId,
    /// The authenticated terminal caller when no hosted run owns the send.
    pub(crate) terminal: Option<TerminalCaller>,
    /// Optional wait registration to commit with the delivery.
    pub(crate) wait: Option<WriteStatement>,
}

impl SessionMessageService {
    /// Interrupt only queued work of the selected calling run. Never withdraw
    /// an admitted provider turn or complete its wait with a second wake.
    pub(in crate::orchestration::session_messages) async fn cancel_outbound(
        &self,
        local: SessionId,
        run: Option<RunId>,
    ) -> Result<(), SessionSendError> {
        let rows = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                peers::pending_from(reader, local).map_err(SessionSendError::from)
            })
            .await?;
        for id in rows {
            let Some(row) = self.delivery(id).await? else {
                continue;
            };
            if row.finished || row.attempted || !row.binding.outgoing {
                continue;
            }
            if row.binding.terminal {
                if run.is_none() {
                    self.write_private(vec![peers::withdraw(id)]).await?;
                    self.states.close_remote(id);
                    if let Some(peers) = self.peers.get() {
                        lock(&peers.terminal).remove(&id);
                    }
                    self.retire_outbound_files(&row).await;
                }
                continue;
            }
            let mut send = self.original(&row).await?;
            if run.is_some() && send.run_id != run {
                continue;
            }
            let context = SendContext::restored(MessageSource::Hosted(local), &send);
            send.state = State::NotDelivered;
            send.reason = Some("Stopped before sending.".into());
            self.store_outbound(&context, send, vec![peers::withdraw(id)], None, false)
                .await?;
            self.retire_outbound_files(&row).await;
            self.drop_wait(&id.to_string(), &context).await?;
        }
        Ok(())
    }
    pub(super) async fn apply_remote(
        &self,
        row: &Delivery,
        receipt: PeerReceipt,
    ) -> Result<(), SessionSendError> {
        let PeerReceipt::Recorded {
            state,
            finished,
            turn,
            reason,
            end,
        } = receipt
        else {
            return Err(SessionSendError::Denied);
        };
        let id = row.binding.route.message_id;
        let Some(current) = self.delivery(id).await? else {
            return Ok(());
        };
        if current.finished {
            return Ok(());
        }
        if finished {
            self.states.close_remote(id);
        } else if state == State::Delivered
            && let Some(turn) = turn
        {
            self.states.remote_turn(&current, turn);
        }
        let mut original = if row.binding.terminal {
            None
        } else {
            Some(self.original(row).await?)
        };
        let last = original
            .as_ref()
            .map(|send| send.state)
            .or(current.terminal_state);
        if !finished && last == Some(state) {
            return Ok(());
        }
        let outcome = end
            .or_else(|| delivery_failure(state, reason.as_deref()))
            .or_else(|| {
                finished.then(|| SessionWaitEnd::Finished {
                    answer: String::new(),
                })
            });
        if row.binding.waiting
            && let Some(end) = outcome.clone()
        {
            let waiting = self
                .waits
                .waits_of(row.local)
                .await?
                .into_iter()
                .find(|wait| {
                    wait.target.message_id == Some(id)
                        && wait.target.wake_id == row.binding.reply_id
                        && wait.target.session_id == row.binding.peer
                });
            if let Some(wait) = waiting {
                self.complete(
                    (wait.session_id, wait.tool_call_id, wait.target.caller_run),
                    wait.target,
                    end,
                )
                .await?;
            }
        } else if !row.binding.waiting && finished && state == State::Replied {
            let body = match outcome {
                Some(SessionWaitEnd::Finished { answer }) => Some(answer),
                Some(SessionWaitEnd::Failed { notice }) => Some(notice),
                _ => None,
            };
            if let Some(body) = body.filter(|text| !text.is_empty()) {
                let name = original.as_ref().map_or_else(
                    || row.binding.peer.to_string(),
                    |send| send.target_name.clone(),
                );
                self.arrive(
                    row.local,
                    row.binding.terminal,
                    MessageSource::Remote(row.binding.peer),
                    name,
                    SessionMessageKind::Answer { body },
                    row.binding.reply_id,
                )
                .await?;
            }
        }
        let writes = vec![
            peers::progress(
                &id.to_string(),
                finished,
                row.binding.terminal.then_some(state),
                None,
            )
            .map_err(encode)?,
        ];
        if let Some(mut send) = original.take() {
            send.state = state;
            send.reason = reason;
            let context = SendContext::restored(MessageSource::Hosted(row.local), &send);
            self.store_outbound(&context, send, writes, None, !finished)
                .await?;
        } else {
            self.write_private(writes).await?;
            if let Some(peers) = self.peers.get() {
                lock(&peers.terminal).remove(&id);
            }
        }
        if finished {
            self.retire_outbound_files(row).await;
        }
        Ok(())
    }

    /// Claim the approval once before sending a create request. An unanswered
    /// call stays closed until purge, with no destination and no pending delivery.
    pub(crate) async fn reserve_peer_start(
        &self,
        owner: SessionId,
        id: QueueItemId,
        digest: &str,
    ) -> Result<(), SessionSendError> {
        let _hold = self.deliveries.acquire(owner).await;
        self.write_private(vec![peers::reserve_start(id, owner, digest)])
            .await
    }

    /// A provider retry cannot turn an admitted message into a second send.
    pub(crate) async fn previous_submission(
        &self,
        call: &CallbackToolInvocation,
        id: QueueItemId,
        hash: &str,
    ) -> Result<Option<String>, SessionSendError> {
        let local = call.session_id;
        let Some(claim) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                peers::read_claim(reader, id).map_err(SessionSendError::from)
            })
            .await?
        else {
            return Ok(None);
        };
        if claim
            .start_digest
            .as_deref()
            .is_some_and(|digest| digest != hash)
        {
            return Err(SessionSendError::Denied);
        }
        let Some(row) = claim.delivery else {
            if let Some(created) = claim.created {
                return Err(SessionSendError::Refused(format!(
                    "{created}\nFirst message not sent."
                )));
            }
            return Err(SessionSendError::Refused(
                "This start was already requested. Check session_list before starting another \
                 session. No first message was queued by this retry."
                    .into(),
            ));
        };
        if row.local != local
            || !row.binding.outgoing
            || row.binding.digest != hash
            || row.binding.opening.is_some() != claim.created.is_some()
        {
            return Err(SessionSendError::Denied);
        }
        let replay = async {
            let state = if let Some(state) = row.terminal_state {
                if row.binding.waiting
                    && let Some(terminal) = &call.terminal
                    && row.binding.terminal_provider.as_ref() == Some(&terminal.provider)
                    && row.binding.terminal_call.as_ref() == Some(&call.tool_call_id)
                    && row.binding.terminal_conversation.as_deref()
                        == Some(terminal.conversation.text().as_str())
                    && let Some(answer) = self.terminal_wait_result(call, hash).await
                {
                    return Ok(Some(answer));
                }
                state
            } else {
                let send = self.original(&row).await?;
                if send.waiting {
                    let bound = sidekicks_store::events::session::read::session_read_bound(
                        &*self.directory.read_damaged_from_sequence,
                        &local,
                        None,
                    );
                    let state = send.state;
                    if let Some(answer) = self
                        .directory
                        .pool
                        .read(ReadLength::Short, move |reader| {
                            sidekicks_session::messaging::receipts::wait_result(
                                reader, &send, bound,
                            )
                            .map_err(SessionSendError::from)
                        })
                        .await?
                    {
                        return Ok(Some(answer));
                    }
                    state
                } else {
                    send.state
                }
            };
            let words = super::super::send::replay_words(state)?;
            Ok(Some(match &claim.created {
                Some(created) => format!("{created}\n{words}"),
                None => words.into(),
            }))
        }
        .await;
        match (replay, claim.created) {
            (Err(error), Some(created)) => {
                let reason = if let SessionSendError::Refused(reason) = error {
                    reason
                } else {
                    tracing::warn!(
                        %id,
                        error = &RedactedError::new(&error) as &(dyn std::error::Error + 'static),
                        "could not read the first peer message"
                    );
                    "Could not confirm the first message. Check session_list.".into()
                };
                Err(SessionSendError::Refused(format!("{created}\n{reason}")))
            }
            (result, _) => result,
        }
    }

    /// Publish acceptance only after the original tool event and route commit.
    pub(crate) async fn admit_outbound(
        &self,
        submission: Submission,
        cancel: AppendCancellation,
    ) -> Result<(), SessionSendError> {
        let Submission {
            alias,
            endpoint,
            grant,
            mut message,
            files,
            digest,
            reply_id,
            target,
            name,
            run,
            tool,
            terminal,
            wait,
        } = submission;
        let route = message.route;
        let local = route.source;
        let _hold = self
            .deliveries
            .acquire_all(std::iter::once(local).chain(alias))
            .await;
        if let Some(alias) = alias
            && !self.accepting(alias).await?
        {
            return Err(SessionSendError::Denied);
        }
        let peers = self.peers.get().ok_or(SessionSendError::Denied)?;
        let selected = endpoint.clone();
        let cancel = cancel.requiring(move || selected.current(&grant));
        if cancel.is_canceled() {
            return Err(SessionSendError::Denied);
        }
        let mut staged = self
            .stage_outbound_files(alias.unwrap_or(local), route.message_id, files, &cancel)
            .await?;
        message.files.clone_from(&staged.files);
        let binding = Binding {
            opening: message.opening.clone(),
            files: message.files.clone(),
            machine: endpoint.machine.clone(),
            pin: endpoint.pin.clone(),
            digest,
            route,
            reply_id,
            terminal_provider: terminal.as_ref().map(|caller| caller.provider.clone()),
            terminal_conversation: terminal
                .as_ref()
                .map(|caller| caller.conversation.to_string()),
            terminal_call: run.is_none().then(|| tool.clone()),
            terminal_level: run.is_none().then_some(message.mode),
            peer: target,
            outgoing: true,
            terminal: run.is_none(),
            waiting: wait.is_some(),
        };
        let mut row = Delivery::new(local, binding);
        row.owner = alias.unwrap_or(local);

        if cancel.is_canceled() {
            return Err(SessionSendError::Denied);
        }
        let mut writes = vec![row.reserve().map_err(encode)?];
        writes.append(&mut staged.publication);
        writes.extend(wait);
        if run.is_none() {
            self.write_private(writes).await?;
            if let Some(caller) = terminal.as_ref() {
                self.states.remember_terminal(&row, caller);
            }
            lock(&peers.terminal).insert(route.message_id, message);
        } else {
            let context = SendContext {
                source: MessageSource::Hosted(local),
                target_session_id: target,
                sender_name: message.name.clone(),
                target_name: name,
                selected_conversation: route.target.conversation,
                is_terminal_target: false,
                terminal_receiver: None,
                run_id: run,
                tool_call_id: Some(tool),
                waiting: row.binding.waiting,
                composer_mentions: None,
                composer_attachments: Vec::new(),
            };
            let delivery = SessionMessageDelivery {
                message_id: route.message_id,
                target: SessionMessageTarget::Hosted(target),
                sender_name: message.name,
                sender: context.peer_sender().ok_or(SessionSendError::Denied)?,
                attachments: Vec::new(),
                kind: SessionMessageKind::Message {
                    body: message.body.into_string(),
                    sender_level: message.mode,
                    hop_chain: self.states.hop_chain(local, run),
                },
            };
            let send = payload_of(delivery, &context, State::Queued, None);
            self.store_outbound(&context, send, writes, Some(cancel), true)
                .await?;
        }
        staged.commit();
        peers.outbox.send_replace(());
        Ok(())
    }

    async fn store_outbound(
        &self,
        context: &SendContext,
        send: SessionMessageUpdatedPayload,
        mut writes: Vec<WriteStatement>,
        cancel: Option<AppendCancellation>,
        open: bool,
    ) -> Result<(), SessionSendError> {
        let initial = cancel.is_some();
        let mut events = self.delivery_events(&send, true, initial, None)?;
        let options = &mut events[0].1;
        options.cancel_before_queue = cancel;
        if !initial {
            writes.extend(Self::sender_notice(context, &send));
        }
        options.transactional_prelude.extend(writes);
        self.log
            .append_together(events)
            .await
            .map_err(delivery_append_error)?;
        self.list_feed.refresh(context.source.peer_id());
        self.publish_progress(context, send.state, send.reason, initial, open);
        self.receipt_changed();
        Ok(())
    }

    pub(super) async fn envelope(
        &self,
        row: &Delivery,
    ) -> Result<Option<PeerMessage>, SessionSendError> {
        let route = row.binding.route;
        if row.binding.terminal {
            let peers = self.peers.get().ok_or(SessionSendError::Denied)?;
            let held = lock(&peers.terminal).get(&route.message_id).cloned();
            if held.is_some() {
                return Ok(held);
            }
            return self.recover_terminal_message(row).await;
        }
        let send = self.original(row).await?;
        let Some(SessionMessageKind::Message {
            body,
            sender_level,
            hop_chain,
        }) = send.content
        else {
            return Err(SessionSendError::Denied);
        };
        Ok(Some(PeerMessage {
            opening: row.binding.opening.clone(),
            route,
            name: send.source_name,
            mode: sender_level,
            hop_chain,
            files: row.binding.files.clone(),
            body: sidekicks_contracts::wire::text::FreeFormText::new(body)
                .map_err(|e| SessionSendError::Internal(Box::new(e)))?,
        }))
    }
}

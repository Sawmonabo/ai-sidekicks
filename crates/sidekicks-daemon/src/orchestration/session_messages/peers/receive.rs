//! Commit the selected recipient's original queue entry and receipt together.
//! Terminal writers have no local log, so reserve their id before handing off.

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::send::{PeerMessage, PeerRoute};
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSent, SessionMessageTarget,
};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::super::paused::{Progress, payload_of};
use super::super::send::{ToolSender, require_authorization};
use super::super::states::SendMove;
use super::{
    Binding, Delivery, Endpoint, MessageSource, PeerReceipt, SendContext, SessionMessageService,
    SessionSendError, State, digest, encode, failed, peers, scoped_id,
};
use crate::orchestration::session_directory::SessionDirectoryEntry;

impl SendContext {
    /// Bind the incoming route before either dispatch or receipt recovery.
    pub(super) fn peer(
        source: SessionId,
        local: SessionId,
        route: PeerRoute,
        terminal: bool,
        sender_name: String,
        target_name: String,
    ) -> Self {
        Self {
            source: MessageSource::Remote(source),
            target_session_id: local,
            sender_name,
            target_name,
            selected_conversation: route.target.conversation,
            is_terminal_target: terminal,
            terminal_receiver: None,
            run_id: None,
            tool_call_id: None,
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        }
    }
}

impl SessionMessageService {
    /// A repeated request can read the first result, even after the recipient
    /// has moved. It cannot choose another recipient or change the contents.
    pub(crate) async fn receive_peer(
        &self,
        endpoint: &Endpoint,
        message: PeerMessage,
        cancel: AppendCancellation,
    ) -> Result<PeerReceipt, SessionSendError> {
        let route = message.route;
        let hash = digest(&message)?;
        let prior = self.lookup_peer(endpoint, route, Some(&hash)).await?;
        if !matches!(prior, PeerReceipt::Missing) {
            return Ok(prior);
        }
        let local = self
            .directory
            .read_entries()
            .await?
            .selected(route.target)
            .and_then(SessionDirectoryEntry::recipient);
        let Some(local) = local else {
            return Ok(failed("The receiving conversation is unavailable."));
        };
        let _hold = self
            .deliveries
            .acquire_all([local, route.target.session_id])
            .await;
        let prior = self.lookup_peer(endpoint, route, Some(&hash)).await?;
        if !matches!(prior, PeerReceipt::Missing) {
            return Ok(prior);
        }
        let listing = self.directory.read_entries().await?;
        let Some(target) = listing.selected(route.target) else {
            return Ok(failed(
                "The receiving conversation changed or its owner could not be verified.",
            ));
        };
        if target.recipient() != Some(local) {
            return Ok(failed("The receiving conversation changed."));
        }
        let terminal = target.origin.is_typed_in_terminal();
        if let Some(opening) = &message.opening
            && (terminal
                || local != route.target.session_id
                || opening.level > message.mode
                || !self
                    .peers
                    .get()
                    .ok_or(SessionSendError::Denied)?
                    .created_for(endpoint, route)
                    .await?)
        {
            return Ok(failed(
                "Could not confirm the original new session. First message not sent.",
            ));
        }
        let mut accepted = self
            .accept_peer_files(endpoint, &message, target, &cancel)
            .await?;
        let context = SendContext::peer(
            scoped_id(&endpoint.machine, endpoint.key, route.source),
            local,
            route,
            terminal,
            format!("{} on {}", message.name, endpoint.name),
            target.label().to_owned(),
        );
        let delivery = SessionMessageDelivery {
            target: if terminal {
                SessionMessageTarget::Terminal(local.to_string())
            } else {
                SessionMessageTarget::Hosted(local)
            },
            message_id: route.message_id,
            sender: context.peer_sender().ok_or(SessionSendError::Denied)?,
            sender_name: context.sender_name.clone(),
            attachments: std::mem::take(&mut accepted.paths),
            kind: SessionMessageKind::Message {
                body: message.body.into_string(),
                sender_level: message.mode,
                hop_chain: message.hop_chain,
            },
        };
        let mut record = Delivery::new(
            local,
            Binding {
                machine: endpoint.machine.clone(),
                pin: endpoint.pin.clone(),
                route,
                opening: message.opening,
                digest: hash,
                files: message.files,
                outgoing: false,
                terminal,
                terminal_provider: terminal.then(|| target.provider.clone()),
                terminal_conversation: target.native_id().filter(|_| terminal).map(str::to_owned),
                terminal_call: None,
                terminal_level: None,
                reply_id: route.message_id,
                peer: context.source.peer_id().ok_or(SessionSendError::Denied)?,
                waiting: false,
            },
        );
        record.owner = route.target.session_id;
        require_authorization(Some(&cancel))?;
        let reserve = record.reserve().map_err(encode)?;
        if !terminal {
            if !self.accepting(local).await? || self.require_writer(local).await.is_err() {
                return Ok(failed("The receiving session cannot accept messages."));
            }
            if let Some(opening) = &record.binding.opening {
                match self
                    .peers
                    .get()
                    .ok_or(SessionSendError::Denied)?
                    .check_opening(local, opening)
                    .await
                {
                    Ok(()) => {}
                    Err(SessionSendError::Refused(words)) => return Ok(failed(words)),
                    Err(error) => return Err(error),
                }
            }
            let send = payload_of(delivery, &context, State::Queued, None);
            self.write_move(send, &context, None, Progress::Peer(&[reserve], &cancel))
                .await?;
            self.schedule_delivery(local);
            return Ok(PeerReceipt::Recorded {
                state: State::Queued,
                finished: false,
                turn: None,
                reason: None,
                end: None,
            });
        }
        self.write_private(vec![reserve, peers::attempt(route.message_id)])
            .await?;
        let id = route.message_id.to_string();
        let sender = ToolSender {
            terminal: None,
            checkout: None,
            wait: None,
            cancel,
        };
        let opened = self.states.open(&delivery, context.clone(), None);
        let result = if opened {
            match self
                .hand_over(delivery, &context, Some(&sender), true)
                .await
            {
                Ok(SessionMessageSent::Sent) => {
                    accepted.keep();
                    PeerReceipt::Recorded {
                        state: State::Sent,
                        finished: false,
                        turn: None,
                        reason: None,
                        end: None,
                    }
                }
                Ok(SessionMessageSent::Refused { words }) => failed(words),
                Ok(SessionMessageSent::Queued) => failed("The terminal cannot queue this message."),
                Err(_) => failed("The provider could not confirm delivery."),
            }
        } else {
            failed("This delivery id is already in use.")
        };
        if opened && matches!(result, PeerReceipt::Recorded { finished: true, .. }) {
            self.states.close(&id);
        }
        if let PeerReceipt::Recorded {
            state, finished, ..
        } = &result
        {
            self.write_private(vec![
                peers::progress(&id, *finished, Some(*state), None).map_err(encode)?,
            ])
            .await?;
        }
        Ok(result)
    }

    pub(in crate::orchestration::session_messages) async fn record_remote_terminal(
        &self,
        change: &SendMove,
    ) -> Result<bool, SessionSendError> {
        let finished = match change.state {
            State::Sent | State::Held => false,
            State::Delivered => change.turn_record.is_none(),
            State::Refused | State::NotDelivered | State::Replied | State::Queued => true,
        };

        self.write_private(vec![
            peers::progress(
                &change.message_id,
                finished,
                Some(change.state),
                change.turn_record.as_deref(),
            )
            .map_err(encode)?,
        ])
        .await?;
        Ok(true)
    }
}

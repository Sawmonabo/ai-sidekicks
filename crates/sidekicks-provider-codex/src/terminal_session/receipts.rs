//! A missing terminal echo gets one history read per conversation or service change.
//! Keep only the route and the original client id while waiting for evidence.

use std::error::Error;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::session_messages::{SessionMessageReceipt, TerminalTurn};
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;

use super::{CodexTerminalTurnEnd, TerminalReadings, publish_terminal_reading, publish_turn_end};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::away::CodexServiceRest;
use crate::session::history::terminal_receipt;

#[derive(Clone)]
pub(super) struct TerminalReceipt {
    pub(super) registry: Arc<CodexServiceRegistry>,
    pub(super) service: Arc<CodexService>,
    pub(super) thread: String,
    pub(super) message: String,
    pub(super) prompt: bool,
    pub(super) known: Option<(String, bool)>,
    pub(super) observed: Option<String>,
    pub(super) readings: TerminalReadings,
}

impl TerminalReceipt {
    // Listen first so a reconnect or end during a read cannot be missed.
    pub(super) async fn read(&self) -> SessionMessageReceipt {
        let mut availability = self.service.watch_availability();
        let mut changes = self
            .service
            .terminal_conversations()
            .listen_status_changes();
        let first = self.inspect().await;
        let mut watch = self.clone();
        match &first {
            SessionMessageReceipt::OpeningUnconfirmed { turn_record } if self.prompt => {
                watch.remember(turn_record);
            }
            SessionMessageReceipt::Unconfirmed => {}
            SessionMessageReceipt::Delivered { .. }
            | SessionMessageReceipt::OpeningUnconfirmed { .. }
            | SessionMessageReceipt::Absent
            | SessionMessageReceipt::Awaiting(_)
            | SessionMessageReceipt::Observing => return first,
        }
        self.service.dependencies().tasks.spawn(async move {
            loop {
                if watch.service.is_serving() {
                    tokio::select! {
                        () = availability.changed() => {}
                        () = changes.next_of(&watch.thread) => {}
                    }
                }
                match availability.rest().await {
                    CodexServiceRest::Up => {}
                    // A timeout from our own read must never schedule another read.
                    CodexServiceRest::Unanswered(_) => continue,
                    CodexServiceRest::ShutDown => return,
                    CodexServiceRest::Down => {
                        let reference = watch.service.conversation_reference(&watch.thread);
                        let Some(next) = watch
                            .registry
                            .await_terminal_owner(reference, &watch.thread)
                            .await
                        else {
                            return;
                        };
                        watch.service = next;
                        availability = watch.service.watch_availability();
                        changes = watch
                            .service
                            .terminal_conversations()
                            .listen_status_changes();
                    }
                }
                let receipt = watch.inspect().await;
                match &receipt {
                    SessionMessageReceipt::Unconfirmed => {}
                    SessionMessageReceipt::OpeningUnconfirmed { turn_record } if watch.prompt => {
                        if watch.observed.is_none() {
                            watch.remember(turn_record);
                            watch.publish(receipt, None, &watch.service.dependencies().tasks);
                        }
                    }
                    SessionMessageReceipt::Delivered { .. }
                    | SessionMessageReceipt::OpeningUnconfirmed { .. }
                    | SessionMessageReceipt::Absent
                    | SessionMessageReceipt::Awaiting(_)
                    | SessionMessageReceipt::Observing => {
                        watch.publish(receipt, None, &watch.service.dependencies().tasks);
                        return;
                    }
                }
            }
        });
        if matches!(first, SessionMessageReceipt::Unconfirmed) {
            SessionMessageReceipt::Observing
        } else {
            first
        }
    }

    fn remember(&mut self, record: &str) {
        let turn: TerminalTurn =
            serde_json::from_str(record).expect("terminal history serialized this turn");
        self.observed = Some(turn.turn);
    }

    async fn inspect(&self) -> SessionMessageReceipt {
        let result = async {
            let connection = self.service.connection()?;
            terminal_receipt(
                &connection,
                &self.thread,
                self.service.conversation_reference(&self.thread),
                &self.message,
                self.known.as_ref().map(|(id, opens)| (id.as_str(), *opens)),
                self.observed.as_deref(),
            )
            .await
        }
        .await;
        result.unwrap_or_else(|error| {
            tracing::warn!(
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                thread_id = %self.thread,
                "could not verify a terminal message"
            );
            SessionMessageReceipt::Unconfirmed
        })
    }

    pub(super) fn publish(
        &self,
        receipt: SessionMessageReceipt,
        ended: Option<oneshot::Receiver<CodexTerminalTurnEnd>>,
        tasks: &TaskTracker,
    ) {
        let Some(reading) = receipt.reading(self.message.clone(), self.prompt) else {
            return;
        };
        let turn = if let SessionMessageReading::Delivered {
            turn_record: Some(record),
            ..
        } = &reading
        {
            serde_json::from_str::<TerminalTurn>(record).ok()
        } else {
            None
        };
        publish_terminal_reading(&self.readings, reading);
        if let Some(turn) = turn {
            tasks.spawn(publish_turn_end(
                Arc::clone(&self.registry),
                Arc::clone(&self.service),
                self.thread.clone(),
                turn.turn,
                self.message.clone(),
                ended,
                Arc::clone(&self.readings),
            ));
        }
    }
}

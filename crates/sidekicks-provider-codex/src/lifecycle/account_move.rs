//! Move the stored binding and the live payer together after earlier usage has drained.
//! Named switches receive the write result. An unnamed queue records its own landing first.

use std::error::Error;
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_provider::driver::contract::account::SessionAccountMove;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::session_account_move::SessionAccountMoveRecorder;
use sidekicks_provider::runtime_binding::store::RuntimeBindingMove;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::port_registration::PortRegistration;

use crate::session::inbound::CodexAccountMove;

/// A switch's actual binding write, shared only with its first-request watch.
pub(crate) struct CommittedMove {
    /// The explicit bindings that moved, absent before the first run adopts a binding.
    pub(crate) bindings: Option<RuntimeBindingMove>,
    /// The account this session left.
    pub(crate) previous: Option<ProviderAccountId>,
}

/// Which bindings accompany the live record at this point in the session queue.
pub(crate) enum CodexMoveBindings {
    /// The conversation moves without a first-request watch.
    Current,
    /// Record the successful write before the queue can close or take a hand-back.
    Switch {
        /// The binding named when the daemon requested the switch.
        named: Option<RuntimeBindingId>,
        /// Shared with the window, even if refusal arrives while the write is pending.
        committed: Arc<OnceLock<CommittedMove>>,
    },
    /// Restore the bindings actually moved, including one replaced by a subsequent run.
    Restore {
        /// The failed login.
        refused: ProviderAccountId,
        /// The forward write precedes this item on the same session queue.
        committed: Arc<OnceLock<CommittedMove>>,
    },
}

impl CodexMoveBindings {
    // Reading a receipt on the queue orders it after the forward write. If that write failed,
    // only the current live record can follow the restored service login.
    fn for_record(
        &self,
        record: impl IntoIterator<Item = RuntimeBindingId>,
    ) -> Option<RuntimeBindingMove> {
        let mut bindings = match self {
            Self::Current => None,
            Self::Switch { named, .. } => named.clone().map(RuntimeBindingMove::from),
            Self::Restore { committed, .. } => {
                committed.get().and_then(|moved| moved.bindings.clone())
            }
        };
        for id in record {
            match &mut bindings {
                Some(bindings) => bindings.include(id),
                None => bindings = Some(id.into()),
            }
        }
        if let Self::Restore { refused, .. } = self {
            bindings.as_mut()?.required_payer = Some(refused.clone());
        }
        bindings
    }
}

impl CodexAccountMove {
    /// Settle in queue order. Publish the new payer only on a successful write, before
    /// releasing parked requests. Recording a move never waits for the first request.
    pub(crate) async fn land(
        self,
        previous: ProviderAccountId,
        record_binding: Option<RuntimeBindingId>,
        conversation: Option<(&dyn RunHost, &str)>,
        bindings: &dyn RuntimeBindingWriter,
        recorder: &PortRegistration<Arc<dyn SessionAccountMoveRecorder>>,
        publish: impl FnOnce(&ProviderAccountId, bool),
    ) {
        let moved = async {
            // An agent can have recorded the next binding before turn/start adopts it.
            // Move both in the same transaction, including on a first-request refusal.
            let opened = if let (Some(agent), Some((engine, thread))) =
                (self.target.independent_agent, conversation)
            {
                engine
                    .read_session_leg(
                        self.target.session_id,
                        crate::DESCRIPTOR.provider_id(),
                        Some(agent),
                    )
                    .await
                    .map_err(DriverError::Internal)?
                    .filter(|leg| {
                        !leg.spawn_config.is_account_pinned
                            && leg.resume_handle.as_deref() == Some(thread)
                    })
                    .map(|leg| leg.id)
            } else {
                None
            };
            let requested = self
                .bindings
                .for_record(record_binding.into_iter().chain(opened));
            if let Some(ids) = &requested {
                bindings
                    .move_account(ids.clone(), self.provider_account_id.clone())
                    .await
                    .map_err(DriverError::Internal)?;
            }
            if let CodexMoveBindings::Switch { committed, .. } = &self.bindings {
                let _first = committed.set(CommittedMove {
                    bindings: requested,
                    previous: Some(previous.clone()),
                });
            }
            Ok::<_, DriverError>(Some(previous))
        }
        .await;
        publish(&self.provider_account_id, moved.is_ok());
        if let Some(report) = self.report {
            let session_id = self.target.session_id;
            match &moved {
                Err(error) => tracing::warn!(
                    %session_id,
                    error = error as &(dyn Error + 'static),
                    "a session's binding was not moved onto the account its service now carries"
                ),
                Ok(Some(previous)) if previous != &self.provider_account_id => {
                    if let Some(recorder) = recorder.port() {
                        let previous = Some(previous.clone());
                        let landing = match report.first_request {
                            Some(request) => SessionAccountMove::watched(
                                self.target,
                                self.provider_account_id,
                                previous,
                                request,
                            ),
                            None => SessionAccountMove::unobserved(
                                self.target,
                                self.provider_account_id,
                                previous,
                            ),
                        };
                        recorder.record_account_moved(landing, report.actor).await;
                    } else {
                        tracing::warn!(
                            %session_id,
                            "a session moved onto another account before its record was registered"
                        );
                    }
                }
                Ok(_) => {}
            }
        }
        let _unheard = self.moved.send(moved);
    }
}

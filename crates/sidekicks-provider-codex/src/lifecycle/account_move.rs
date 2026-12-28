//! A session's move onto another account as its task makes it: the record's account at once, its
//! bindings once the spend metered before is recorded, then the move answered to the switch that
//! waits on it, or, where none waits and the move took the session off another account, reported
//! to the daemon's record of a move no switch settles, by the person whose switch moved the
//! service where one did.

use std::error::Error;
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::account::{MoveTarget, SessionAccountMove};
use sidekicks_provider::driver::contract::error::DriverError;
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
    /// Only the record moves.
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
    fn for_record(&self, record: Option<RuntimeBindingId>) -> Option<RuntimeBindingMove> {
        let mut bindings = match self {
            Self::Current => None,
            Self::Switch { named, .. } => named.clone().map(RuntimeBindingMove::from),
            Self::Restore { committed, .. } => {
                committed.get().and_then(|moved| moved.bindings.clone())
            }
        };
        if let Some(id) = record {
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

/// One session's move of its bindings onto another account, planned on its task.
pub(crate) struct CodexBindingMove {
    session_id: SessionId,
    // The binding actually in use when the session processes this login.
    record_binding: Option<RuntimeBindingId>,
    account_move: CodexAccountMove,
    // Captured in frame order, before a later login can change the session again.
    previous: Option<ProviderAccountId>,
}

impl CodexBindingMove {
    /// Plans `account_move` for `session_id`, whose record, where it has one, runs on the account
    /// and binding `record` names: the record's account is moved at once, and its binding joins
    /// the bindings to move.
    pub(crate) fn plan(
        session_id: SessionId,
        record: Option<(&mut ProviderAccountId, Option<&RuntimeBindingId>)>,
        account_move: CodexAccountMove,
    ) -> Self {
        let (previous, record_binding) = match record {
            Some((account, binding_id)) => (
                Some(std::mem::replace(
                    account,
                    account_move.provider_account_id.clone(),
                )),
                binding_id.cloned(),
            ),
            None => (None, None),
        };
        Self {
            session_id,
            record_binding,
            account_move,
            previous,
        }
    }

    /// Moves the named and recorded bindings together through `bindings`, then
    /// answers the switch waiting on the move; where none waits, a move that took the session off
    /// another account goes to `recorder` once every binding moved, with the watch of its first
    /// request where the switch keeps one, and a failure is logged.
    pub(crate) async fn land(
        self,
        bindings: &dyn RuntimeBindingWriter,
        recorder: &PortRegistration<Arc<dyn SessionAccountMoveRecorder>>,
    ) {
        let Self {
            session_id,
            record_binding,
            account_move,
            previous,
        } = self;
        let requested = account_move.bindings.for_record(record_binding);
        let moved = if let Some(ids) = &requested {
            bindings
                .move_account(ids.clone(), account_move.provider_account_id.clone())
                .await
                .map_err(DriverError::Internal)
        } else {
            Ok(None)
        };
        // A live record has already seen every earlier login in frame order.
        let moved = moved.map(|stored| previous.or(stored));
        if let (CodexMoveBindings::Switch { committed, .. }, Ok(previous)) =
            (account_move.bindings, &moved)
        {
            let _first = committed.set(CommittedMove {
                bindings: requested,
                previous: previous.clone(),
            });
        }
        // The switch that asked may have stopped waiting.
        if let Some(waiting) = account_move.moved {
            let _unheard = waiting.send(moved);
            return;
        }
        let previous = match moved {
            Ok(previous) => previous,
            Err(error) => {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn Error + 'static),
                    "a session's binding was not moved onto the account its service now carries"
                );
                return;
            }
        };
        if previous
            .as_ref()
            .is_none_or(|id| *id == account_move.provider_account_id)
        {
            return;
        }
        let Some(recorder) = recorder.port() else {
            tracing::warn!(
                %session_id,
                "a session moved onto another account before its record was registered"
            );
            return;
        };
        let target = MoveTarget {
            session_id,
            independent_agent: account_move.independent_agent,
        };
        let landed_on = account_move.provider_account_id;
        let moved = match account_move.first_request {
            Some(first_request) => {
                SessionAccountMove::watched(target, landed_on, previous, first_request)
            }
            None => SessionAccountMove::unobserved(target, landed_on, previous),
        };
        recorder
            .record_account_moved(moved, account_move.actor)
            .await;
    }
}

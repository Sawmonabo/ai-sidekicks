//! The run each routed Codex ask belongs to, named on the session's task before the ask is handed
//! on: a helper's ask to the helper's child run, else the run of the turn it names, else, where it
//! names none and needs none, the session's sole active run. A named turn no live route resolves is
//! refused, never attributed to the sole active run, which would decide it for a run that did not
//! ask. An attributed approval or question is held for its card; a dynamic tool's call is refused,
//! since the daemon declares no tool for Codex to call.

use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::delivery::asks::{CodexAskHandOff, refuse};
use crate::run::routes::CodexRunRoutes;
use crate::server_requests::{
    CodexAskKind, CodexAskOwner, CodexInboundServerRequest, CodexRoutedAskAttribution,
    CodexRoutedAskTurnId, CodexServerRequestDecision, compose_routed_ask_refusal_reason,
    read_routed_ask_turn_id,
};
use crate::service::supervisor::routing::read_codex_ask_thread_id;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// A card can answer only the delivery that opened it. Releasing the card also releases
/// the connection's observer, including when a session leaves a shared service.
pub(super) struct HeldCard<T> {
    /// What the admitted request asked.
    pub(super) details: T,
    /// The account to report a failed withdrawal against after the record is gone.
    pub(super) account: ProviderAccountId,
    /// Cancels a card that has not finished opening.
    pub(super) let_go: CancellationToken,
    /// The original dial for a final refusal when the card cannot be raised.
    pub(super) connection: Weak<CodexAppServerConnection>,
    run_id: RunId,
    key: String,
}

impl<T> HeldCard<T> {
    /// Binds this card to its exact delivery, unless the provider withdrew it during intake.
    pub(super) fn hold(
        record: &CodexSessionRecord,
        request: &CodexInboundServerRequest,
        run_id: RunId,
        details: T,
    ) -> Option<Self> {
        let connection = record.service.connection().ok()?;
        connection.holds_request(&request.request_id).then(|| Self {
            details,
            account: record.provider_account_id.clone(),
            let_go: CancellationToken::new(),
            connection: Arc::downgrade(&connection),
            run_id,
            key: request.request_id.clone(),
        })
    }

    /// Whether this is still the admitted run on its original connection.
    pub(super) fn accepts(
        &self,
        run_id: RunId,
        connection: &Arc<CodexAppServerConnection>,
    ) -> bool {
        self.run_id == run_id
            && !self.let_go.is_cancelled()
            && self.connection.ptr_eq(&Arc::downgrade(connection))
    }
}

impl<T> Drop for HeldCard<T> {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.upgrade() {
            connection.forget_held_request(&self.key);
        }
    }
}

/// Where a decided ask's decision goes; a dropped sender refuses the ask.
pub(crate) type CodexAskDecisionSender =
    oneshot::Sender<Result<CodexServerRequestDecision, DriverError>>;

/// What the session's task hands each routed ask to: the run routes it attributes by and the
/// hand-off that holds an approval or a question.
pub(crate) struct CodexAskIntake {
    /// The hand-off that holds an approval or a question for its card.
    pub(crate) hand_off: Arc<CodexAskHandOff>,
    /// The driver's run routes, which name a run's binding.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
}

impl CodexAskIntake {
    /// Decides one ask of `record`'s session on its task and sends the decision on `decision`: a
    /// dynamic tool's call is refused, since the daemon declares no tool, an ask that cannot be
    /// attributed is refused, and an approval or a question is held once its card is dispatched.
    /// The task never waits for the person.
    pub(crate) async fn take(
        &self,
        record: &CodexSessionRecord,
        request: CodexInboundServerRequest,
        decision: CodexAskDecisionSender,
    ) {
        if request.ask_kind == CodexAskKind::CallbackTool {
            let reason = format!(
                "The daemon serves no tool for the provider's \"{}\" request.",
                request.method.method()
            );
            send_decision(decision, refuse(reason));
            return;
        }
        let owner = match attribute_codex_ask(record, &self.run_routes, &request) {
            CodexRoutedAskAttribution::Refused { reason } => {
                send_decision(decision, refuse(reason));
                return;
            }
            CodexRoutedAskAttribution::Attributed { owner } => Some(owner),
            CodexRoutedAskAttribution::Unattributed { owner } => owner,
        };
        let held = self.hand_off.hold(record, owner, &request).await;
        send_decision(decision, held);
    }
}

/// Names the run `request` of `record`'s session belongs to and the binding its permission ask
/// goes on, or refuses it: a helper's ask is its child run's, a named turn its live run's, and an
/// ask that names no turn and needs none the sole active run's. A named turn no live route
/// resolves is refused and reported.
pub(crate) fn attribute_codex_ask(
    record: &CodexSessionRecord,
    run_routes: &CodexRunRoutes,
    request: &CodexInboundServerRequest,
) -> CodexRoutedAskAttribution {
    let method = request.method.method();
    let owner_of = |run_id: RunId| {
        run_routes.binding_for(run_id).map(|binding| CodexAskOwner {
            run_id,
            binding_id: binding.binding_id,
        })
    };
    let thread_id = read_codex_ask_thread_id(&request.params);
    // A previous lead can stay subscribed after a fork for its background commands.
    // Only the current lead can inherit the session's turn or sole active run.
    if thread_id.as_deref() != Some(record.thread_id.as_str()) {
        let child = thread_id
            .as_ref()
            .and_then(|thread| record.delivery.child_run_by_thread_id.get(thread));
        if let Some(child) = child
            && let Some(bound) = &child.bound
            && child
                .admission
                .as_ref()
                .is_some_and(|admission| admission.run_id == bound.child_run_id)
        {
            return CodexRoutedAskAttribution::Attributed {
                owner: CodexAskOwner {
                    run_id: bound.child_run_id,
                    binding_id: child.binding_id.clone(),
                },
            };
        }
        return CodexRoutedAskAttribution::Refused {
            reason: format!(
                "The provider's \"{method}\" request came from a conversation \
                 without an active run, so no one can answer it."
            ),
        };
    }
    let turn_id = read_routed_ask_turn_id(&request.params);
    if let CodexRoutedAskTurnId::Resolvable(turn_id) = &turn_id
        && let Some(owner) = record.active_turn_run(turn_id).and_then(owner_of)
    {
        return CodexRoutedAskAttribution::Attributed { owner };
    }
    if turn_id == CodexRoutedAskTurnId::Absent {
        return CodexRoutedAskAttribution::Unattributed {
            owner: record.sole_active_run().and_then(owner_of),
        };
    }
    report_turn_unresolved(request, &turn_id);
    CodexRoutedAskAttribution::Refused {
        reason: compose_routed_ask_refusal_reason(request.method, &turn_id),
    }
}

// Reports a refused ask whose named turn no live route resolves.
fn report_turn_unresolved(request: &CodexInboundServerRequest, turn_id: &CodexRoutedAskTurnId) {
    let (recorded, is_turn_id_cut) = match turn_id {
        CodexRoutedAskTurnId::Absent => (None, false),
        CodexRoutedAskTurnId::Resolvable(turn_id) => (Some(turn_id.clone()), false),
        CodexRoutedAskTurnId::Unresolvable { recorded } => (Some(recorded.clone()), true),
    };
    CodexTransportDiagnostic::RoutedAskTurnUnresolved {
        method: request.method.method().to_owned(),
        turn_id: recorded,
        is_turn_id_cut,
    }
    .report();
}

fn send_decision(decision: CodexAskDecisionSender, decided: CodexServerRequestDecision) {
    // The connection that asked closed first; nothing waits for the decision.
    let _unheard = decision.send(Ok(decided));
}

#[cfg(test)]
mod tests;

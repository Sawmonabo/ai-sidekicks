//! Moving a conversation once idle, even if the destination is replaced while we wait.

use std::sync::Arc;

use sidekicks_provider::driver::session_control::{DriverResumeResult, ProviderBuildChange};

use super::{
    ClaimedIdle, CodexServiceRecovery, MoveToward, report_restart_failed, wait_for_agents,
};
use crate::run::turn_end_waiters::CodexTurnWait;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::calls::wait_for_codex_turns;
use crate::session::inbound::CodexSessionInboundSender;

// The queue stays the same while its service changes. A dropped task releases its mark.
struct TransferMark {
    recovery: Arc<CodexServiceRecovery>,
    inbound: CodexSessionInboundSender,
    observed: CodexServiceId,
    released: bool,
}

impl TransferMark {
    // Scheduling shares this lock. A promotion that found the queue already claimed is
    // visible here. One that arrives after removal can claim it again.
    fn finish(&mut self, from: Option<&CodexService>) -> bool {
        let mut state = self.recovery.lock();
        if let Some(from) = from
            && let Some(current) = self
                .recovery
                .dependencies
                .services
                .home_service(&from.home().codex_home)
            && current.home() == from.home()
            && current.id() != from.id()
            && current.id() != self.observed
        {
            self.observed = current.id();
            return true;
        }
        let id = self.inbound.session_id();
        let moves = state.transfers.get_mut(&id).expect("the queue's move");
        moves.retain(|active| !active.same_receiver(&self.inbound));
        if moves.is_empty() {
            state.transfers.remove(&id);
        }
        self.released = true;
        false
    }
}

impl Drop for TransferMark {
    fn drop(&mut self) {
        if !self.released {
            self.finish(None);
        }
    }
}

impl CodexServiceRecovery {
    /// Keep one worker per queue through a chain of promotions, including the interval
    /// when the queue is attached to both services during resume.
    pub(super) fn schedule_transfer(
        self: &Arc<Self>,
        inbound: CodexSessionInboundSender,
        from: &Arc<CodexService>,
        promoted: CodexServiceId,
        change: Option<&ProviderBuildChange>,
    ) {
        let mut state = self.lock();
        let moves = state.transfers.entry(inbound.session_id()).or_default();
        if moves.iter().any(|active| active.same_receiver(&inbound)) {
            return;
        }
        moves.push(inbound.clone());
        drop(state);
        let mut mark = TransferMark {
            recovery: Arc::clone(self),
            inbound,
            observed: promoted,
            released: false,
        };
        let mut from = Arc::clone(from);
        let mut change = change.cloned();
        self.dependencies.tasks.spawn(async move {
            loop {
                from = mark
                    .recovery
                    .move_when_idle(&mark.inbound, from, &mut change, &mut mark.observed)
                    .await;
                if !mark.finish(Some(&from)) {
                    return;
                }
            }
        });
    }

    // Follow a later replacement unless another move took the session off `from`.
    async fn move_when_idle(
        &self,
        inbound: &CodexSessionInboundSender,
        mut from: Arc<CodexService>,
        change: &mut Option<ProviderBuildChange>,
        observed: &mut CodexServiceId,
    ) -> Arc<CodexService> {
        loop {
            // Independent agents have separate slots. Keep them on this
            // service with the lead until their last run releases the queue.
            tokio::select! {
                () = from.when_shut_down(), if from.kind() != CodexServiceKind::Terminal => break,
                () = inbound.closed() => break,
                () = wait_for_agents(&from, Some(inbound.session_id())) => {}
            }
            match self.claim_idle(inbound).await {
                ClaimedIdle::Idle(claim, reading) => {
                    let services = &self.dependencies.services;
                    let to = if from.kind() == CodexServiceKind::Account {
                        services.transfer_target(&from, &reading.provider_account_id)
                    } else {
                        services.home_service(&from.home().codex_home)
                    };
                    let Some(to) = to.filter(|to| {
                        Arc::ptr_eq(&reading.service, &from) && !Arc::ptr_eq(to, &from)
                    }) else {
                        break;
                    };
                    // Mark the destination before any wait on its login.
                    let Some(toward) = MoveToward::begin(self, &to) else {
                        break;
                    };
                    *observed = to.id();
                    let _payers = if from.kind() == CodexServiceKind::Account {
                        // Acquire before checking a held switch. If one is
                        // waiting, let this queue consume its landed move first.
                        let source = from.lease_turn();
                        if let Some(mut held) = from.dependencies().switching.held_login() {
                            drop(source);
                            drop(toward);
                            drop(claim);
                            tokio::select! {
                                () = inbound.closed() => break,
                                _ = held.wait_for(|count| *count == 0) => continue,
                            }
                        }
                        let account = &reading.provider_account_id;
                        if !reading
                            .connection
                            .as_ref()
                            .is_ok_and(|dial| from.serves_account_on(account, dial))
                        {
                            break;
                        }
                        // No source conversations leave until both accounts
                        // are confirmed and held through resume and attachment.
                        let held = match to.check_personal_home() {
                            Ok(()) => {
                                to.dependencies()
                                    .switching
                                    .hold_for_transfer(&to, account)
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                        let current = services.transfer_target(&from, account);
                        if to.personal_home_changed()
                            || current.as_ref().is_none_or(|now| !Arc::ptr_eq(now, &to))
                        {
                            // Keep the original routes. A successful promotion picks the
                            // session up again, including one that joined this move.
                            break;
                        }
                        match held {
                            Ok(target) => Some((source, target)),
                            Err(error) => {
                                report_restart_failed(&to, &error);
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    let told = self.read_told_change(change.take(), &to);
                    let resumed = match self.move_claimed(inbound, &from, &to, *reading).await {
                        Some(outcome) => {
                            Some(self.settle_resumed(&to, inbound, claim, outcome).await)
                        }
                        None => None,
                    };
                    let Some(result) = resumed else {
                        to.detach_session(inbound);
                        break;
                    };
                    let is_resumed = matches!(result, DriverResumeResult::Resumed { .. });
                    // The service the record runs on keeps the session; the other lets it go.
                    if is_resumed {
                        from.detach_session(inbound);
                    } else {
                        to.detach_session(inbound);
                    }
                    drop(toward);
                    self.report_moved(&to, inbound, result, told.as_ref()).await;
                    if !is_resumed {
                        break;
                    }
                    self.retire_when_empty(&from);
                    from = to;
                }
                ClaimedIdle::Busy => {
                    if wait_for_codex_turns(inbound, CodexTurnWait::Idle, None)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                ClaimedIdle::Gone => break,
            }
        }
        self.retire_if_replaced(&from);
        from
    }
}

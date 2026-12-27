//! Move a specific live launch when its foreground and background work allow it.

use std::sync::Arc;

use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, ProviderBuildChange, ProviderBuildTarget,
};
use sidekicks_std::mutex_lock::lock;

use super::ClaudeSessionRestarts;
use super::relaunch::ClaudeRelaunch;
use crate::DESCRIPTOR;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::state::LiveClaudeSession;

/// Keep the request replaceable until the old launch is reserved. A frame can
/// signal readiness again while the writer check is still running.
pub(super) struct PendingBuild {
    pub(super) change: ProviderBuildChange,
    pub(super) checking: bool,
}

impl ClaudeSessionRestarts {
    /// Check each live launch independently. A session can still run an older
    /// version than the one found by the previous installation check.
    pub(crate) fn move_to_provider_build(self: &Arc<Self>, target: &ProviderBuildTarget) {
        for live in self.slots.live_sessions() {
            if live
                .spawn_bound_legs
                .guest
                .as_ref()
                .map(|guest| &guest.place)
                != target.place.as_ref()
            {
                continue;
            }
            let mut table = lock(&self.table);
            let id = live.session_id;
            if table.is_stopped
                || self
                    .slots
                    .live_session(id)
                    .is_none_or(|held| !Arc::ptr_eq(&held, &live))
            {
                continue;
            }
            let running = live.spawned_version.cli_version.parsed_version.as_deref();
            let Some(change) = target.change_from(running) else {
                table.pending_build_moves.remove(&id);
                continue;
            };
            if table
                .pending_build_moves
                .get(&id)
                .is_some_and(|pending| pending.change == change && pending.checking)
            {
                continue;
            }
            table.pending_build_moves.insert(
                id,
                PendingBuild {
                    change,
                    checking: false,
                },
            );
            drop(table);
            self.start_waiting_build(&live);
        }
    }

    /// A turn release or the last background frame can make a waiting move due.
    pub(super) fn start_waiting_build(self: &Arc<Self>, live: &Arc<LiveClaudeSession>) -> bool {
        let change = {
            let mut table = lock(&self.table);
            let Some(pending) = table.pending_build_moves.get_mut(&live.session_id) else {
                return false;
            };
            if pending.checking || self.build_held(live) {
                return true;
            }
            if self
                .slots
                .live_session(live.session_id)
                .is_none_or(|held| !Arc::ptr_eq(&held, live))
            {
                return false;
            }
            if live.spawned_version.cli_version.parsed_version.as_deref()
                != Some(pending.change.from_version.as_str())
            {
                table.pending_build_moves.remove(&live.session_id);
                return false;
            }
            pending.checking = true;
            pending.change.clone()
        };
        let (restarts, live) = (Arc::clone(self), Arc::clone(live));
        tokio::spawn(async move {
            if let Err(error) = restarts.move_to_build(&live, &change).await {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the move to a new provider build",
                    &error,
                );
            }
        });
        true
    }

    fn build_held(&self, live: &LiveClaudeSession) -> bool {
        self.routes.is_turn_held(live.session_id) || self.has_background_work(live)
    }

    async fn move_to_build(
        &self,
        live: &Arc<LiveClaudeSession>,
        change: &ProviderBuildChange,
    ) -> Result<(), DriverError> {
        let session_id = live.session_id;
        let reason = ClaudeRelaunch::Build(change.clone());
        let resumed = self.relaunch(live, reason).await.inspect_err(|_| {
            // A refused writer must not retry on every incoming frame. The next
            // installation check can make a fresh request.
            let mut table = lock(&self.table);
            if table
                .pending_build_moves
                .get(&session_id)
                .is_some_and(|pending| pending.change == *change)
            {
                table.pending_build_moves.remove(&session_id);
            }
        })?;
        let Some((relaunching, answer)) = resumed else {
            return Ok(());
        };
        let landed = change.landed_on(&answer.result);
        if !matches!(answer.result, DriverResumeResult::Resumed { .. }) {
            self.report_gone(session_id);
        }
        self.record_relaunch(session_id, answer).await?;
        // A carried account watch can hand back this binding only after it exists.
        drop(relaunching);
        if let Some(landed) = landed {
            self.post_notice(session_id, DESCRIPTOR.update_notice(session_id, &landed))
                .await;
        }
        Ok(())
    }
}

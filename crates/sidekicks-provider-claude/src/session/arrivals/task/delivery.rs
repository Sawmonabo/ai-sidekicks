//! Own deliveries queued between frames on one session's task.

use std::sync::Arc;

use sidekicks_contracts::session::controls::methods::PermissionLevel;

use super::ClaudeSessionTask;
use crate::frame_routing::MirroredUsage;
use crate::session::arrivals::ClaudeOwnDelivery;

impl ClaudeSessionTask {
    // A retired process still answers dispatch callers. Only a bound process can bill
    // a correction, cut a turn or start a move when a daemon end releases the hold.
    pub(super) async fn take_delivery(&self, delivery: ClaudeOwnDelivery) {
        let services = &self.services;
        let bound = self.is_bound();
        if bound
            && let ClaudeOwnDelivery::MirroredRequest(report) = &delivery
            && let Some(MirroredUsage::Growth(delta)) = &report.usage
        {
            let reviewed = self.level() == Some(PermissionLevel::Reviewed);
            services
                .exports
                .streamed(self.export_holder(), delta, reviewed);
        }
        let had_background =
            if bound && let ClaudeOwnDelivery::RemovedHelper(emission, _) = &delivery {
                self.close_ended_commands(emission);
                self.stream.has_background_work()
            } else {
                false
            };
        let can_release_hold = matches!(
            delivery,
            ClaudeOwnDelivery::RemovedHelper(..)
                | ClaudeOwnDelivery::DaemonEnd { .. }
                | ClaudeOwnDelivery::CarriedRelease { .. }
                | ClaudeOwnDelivery::TooLongEnd { .. }
        );
        let stream = &services.delivery;
        let too_long_run = stream
            .take_own_delivery(&self.stream, delivery, bound)
            .await;
        self.release_background_hold(had_background);
        if let Some(run_id) = too_long_run {
            services
                .cuts
                .hand_back_too_long_turn(Arc::clone(&self.live), run_id);
        }
        if can_release_hold && self.is_bound() {
            services.restarts.start_moves_waiting_for_turn(&self.live);
        }
    }
}

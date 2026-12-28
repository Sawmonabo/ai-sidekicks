//! Settle the previous daemon's work before watches start, then resume waiting runs
//! after providers have completed their first reads.

use std::error::Error;
use std::sync::Arc;

use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::error::DaemonStartError;
use crate::daemon::process::DaemonProcess;
use crate::daemon::process::session_services::{SessionServices, follow_binding_cursors};
use crate::ipc::handlers::cloud::CloudMethods;
use crate::ipc::handlers::run::recovery::RunRecovery;
use crate::orchestration::budget_accountant::limits::LimitChanges;
use crate::orchestration::provider_switch::ProviderSwitches;

impl DaemonProcess {
    pub(super) async fn recover_sessions(
        &mut self,
        followers: &Arc<SessionEventFollowers>,
        cloud: &Arc<CloudMethods>,
    ) -> (bool, FollowerAttachment) {
        let session = self
            .session
            .as_ref()
            .expect("session services are built before recovery");
        // Attached before the recovery pass, whose resumes end runs on the bindings they open.
        let binding_cursors = follow_binding_cursors(session, followers);
        // Close old windows before the recovery pass or socket can start new commands.
        session.settle_command_windows().await;
        // Recovery must mark damaged sessions before listing turn ends left by the last run.
        let recovery_ran = Arc::new(Notify::new());
        let recovered = Arc::clone(&recovery_ran);
        self.turn_capturing = Some(
            session
                .turn_capture
                .start(followers, async move { recovered.notified().await }),
        );
        // Settle the last stop before other log followers or folder watches start.
        let has_recovery_run = self
            .recovery
            .as_ref()
            .expect("the recovery pass is built with the start's inputs")
            .run(&self.work_stop)
            .await;
        // An incomplete pass can leave damaged sessions unmarked. Defer dependent work.
        if has_recovery_run {
            recovery_ran.notify_one();
            cloud.recover(&self.work_stop).await;
        }
        (has_recovery_run, binding_cursors)
    }
}

pub(super) async fn recover_queue(
    session: &SessionServices,
    files: Option<&RunRecovery>,
    switches: &ProviderSwitches,
    limits: &Arc<LimitChanges>,
    stop: &CancellationToken,
) -> Result<(), DaemonStartError> {
    // Resume accepted file work before any new lead can take the checkout.
    if let Some(files) = files {
        files.recover_files(stop).await;
    }
    let queue = &session.queue;
    switches
        .rearm(&session.interventions, &queue.admission())
        .await;
    for (session_id, error) in queue
        .recover()
        .await
        .map_err(|error| DaemonStartError::QueueRecovery(Box::new(error)))?
    {
        tracing::warn!(
            %session_id,
            error = &error as &(dyn Error + 'static),
            "a session's waiting runs could not be recovered, so they wait for its next send"
        );
    }
    limits
        .recover()
        .await
        .map_err(|error| DaemonStartError::QueueRecovery(Box::new(error)))
}
